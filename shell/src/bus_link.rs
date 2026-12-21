//! The shell's side of one D-Bus service: the one connection it is heard,
//! read and commanded over, kept up for the life of the shell.
//!
//! [`BusLink`] owns that connection and knows whether it is there and whether
//! anyone owns the service's name. It tells its owner so, as [`LinkEvent`]s:
//!
//! ```text
//!              connected, name owned            connected, name unowned
//!   (start) ───────────── Up ────────▶ UP ◀─── Up ─────── DOWN
//!      ▲                                │                  ▲ │
//!      │                                ├── name lost: Down┘ │
//!      └── connection lost: Down ───────┴────────────────────┘
//! ```
//!
//! - Without a connection it tries again after a pause that grows to
//!   [`RETRY_MAX`]: there is nothing to wait on.
//! - Connected, it waits for the bus's own `NameOwnerChanged`, however long
//!   the name goes unowned: a service that starts is known at once.
//! - `Up` also follows every change of owner. Whatever was known of the
//!   service before an `Up` may be out of date: signals were missed, or it is
//!   another process by now. Subscribed before the owner is asked for, it
//!   misses none after.
//! - [`LinkEvent::Stale`] says the same without a break in the connection: a
//!   command got no answer, so whether it was carried out is not known.
//!
//! What to do with an `Up` or a `Stale` (read the service's state again) is
//! the owner's to decide; for notifications see `notif_view::Forwarder`.
//! Nothing here is about notifications: the name, path and signals are the
//! owner's, so the shell's other clients can move onto it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use futures_util::StreamExt as _;
use zbus::message::Message;

/// How long one call waits for its reply. zbus waits forever unless told
/// otherwise, and a service that never replies would then hold the calling
/// thread for the rest of the session.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a read waits for the commands queued before it. A service that
/// never answers holds the queue at most [`CALL_TIMEOUT`] per command; past
/// this the read goes ahead, unordered, rather than hang.
const COMMAND_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

/// The first and the longest pause between two tries at something that keeps
/// failing: well under the 5 s the shortest popup is up for, until it has
/// failed for a while.
pub const RETRY_FIRST: Duration = Duration::from_millis(250);
pub const RETRY_MAX: Duration = Duration::from_secs(5);

/// The pause after one more failure, given the one before it.
#[must_use]
pub fn next_pause(last: Duration) -> Duration {
    (last * 2).clamp(RETRY_FIRST, RETRY_MAX)
}

const BUS: &str = "org.freedesktop.DBus";

/// Which bus to connect to.
#[derive(Debug, Clone)]
pub enum Bus {
    Session,
    /// The bus at an address: a test's own.
    At(String),
}

/// What a [`BusLink`] tells its owner; see the module's own doc.
#[derive(Debug)]
pub enum LinkEvent {
    Up,
    Down,
    /// A command got no answer.
    Stale,
    /// A signal from the name's owner, on the service's path. (Whatever any
    /// other process sends with that path is dropped.)
    Signal(Message),
}

/// Takes each event; `false` once nobody listens any more.
type Sink = Box<dyn Fn(LinkEvent) -> bool + Send + Sync>;

/// A service's name and object path on the bus.
#[derive(Debug, Clone, Copy)]
pub struct Service {
    pub name: &'static str,
    pub path: &'static str,
}

/// See the module's own doc.
pub struct BusLink {
    line: Arc<Line>,
    /// `None` when its thread could not start, and commands then run on the
    /// caller.
    commands: Option<CommandQueue>,
}

/// What the link's threads share: the connection, as it is right now.
pub struct Line {
    bus: Bus,
    service: Service,
    sink: Sink,
    conn: Mutex<Option<zbus::blocking::Connection>>,
    /// Counts the changes of owner.
    epoch: AtomicU64,
}

/// One command: what it calls, and whether that worked.
type Command = Box<dyn FnOnce(&Line) -> zbus::Result<()> + Send>;

impl BusLink {
    /// A link to `service`, not connected before [`BusLink::connect`].
    #[must_use]
    pub fn new(
        bus: Bus,
        service: Service,
        sink: impl Fn(LinkEvent) -> bool + Send + Sync + 'static,
    ) -> Self {
        let line = Arc::new(Line {
            bus,
            service,
            sink: Box::new(sink),
            conn: Mutex::new(None),
            epoch: AtomicU64::new(0),
        });
        BusLink {
            commands: CommandQueue::spawn(Arc::clone(&line)),
            line,
        }
    }

    /// Start connecting, and keep at it, on a thread of its own.
    ///
    /// # Errors
    /// When that thread cannot be started.
    pub fn connect(&self) -> std::io::Result<()> {
        let line = Arc::clone(&self.line);
        std::thread::Builder::new()
            .name("bus-link".into())
            .spawn(move || line.run())
            .map(drop)
    }

    /// Call a method and wait for its reply, after every command issued
    /// before it: up to 40 s against a service that answers nothing. Never
    /// for the loop thread.
    ///
    /// # Errors
    /// The service's own error reply, or no (usable) reply.
    pub fn read<A, T>(&self, iface: &str, member: &str, args: &A) -> zbus::Result<T>
    where
        A: serde::Serialize + zbus::zvariant::DynamicType,
        T: for<'d> serde::Deserialize<'d> + zbus::zvariant::Type,
    {
        if let Some(commands) = &self.commands {
            commands.drain();
        }
        self.line.call(iface, member, args)?.body().deserialize()
    }

    /// Queue `command` and return at once. Commands run one at a time, in
    /// order, on a thread of their own; a failure is logged there, and one
    /// for want of an answer is a [`LinkEvent::Stale`]. One whose turn comes
    /// after the name has changed hands is dropped: it was meant for the last
    /// owner, and the ids in it are another's by now.
    pub fn command(
        &self,
        what: &'static str,
        command: impl FnOnce(&Line) -> zbus::Result<()> + Send + 'static,
    ) {
        let epoch = self.line.epoch.load(Ordering::SeqCst);
        let command: Command = Box::new(move |line| {
            if line.epoch.load(Ordering::SeqCst) != epoch {
                tracing::debug!(what, "a command for an earlier owner; dropped");
                return Ok(());
            }
            let done = command(line);
            if let Err(err) = &done {
                tracing::warn!(?err, what, "a command failed");
            }
            done
        });
        let unqueued = match &self.commands {
            Some(commands) => commands.push(command).err(),
            None => Some(command),
        };
        // No command thread: run it here, blocking, rather than drop it.
        if let Some(command) = unqueued {
            self.line.obey(command);
        }
    }
}

/// Whether a call failed because the service has no such method (or
/// interface): an older one, not an unreachable one.
#[must_use]
pub fn is_unknown_method(err: &zbus::Error) -> bool {
    matches!(
        err,
        zbus::Error::MethodError(name, _, _)
            if name.as_str() == "org.freedesktop.DBus.Error.UnknownMethod"
                || name.as_str() == "org.freedesktop.DBus.Error.UnknownInterface"
    )
}

impl Line {
    /// Call a method of the service over the connection there is now.
    ///
    /// # Errors
    /// As [`BusLink::read`].
    pub fn call<A>(&self, iface: &str, member: &str, args: &A) -> zbus::Result<Message>
    where
        A: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let conn = self.slot().clone();
        let Some(conn) = conn else {
            return Err(std::io::Error::from(std::io::ErrorKind::NotConnected).into());
        };
        let Service { name, path } = self.service;
        conn.call_method(Some(name), path, Some(iface), member, args)
    }

    /// The connection's slot. Nothing panics with it locked.
    fn slot(&self) -> std::sync::MutexGuard<'_, Option<zbus::blocking::Connection>> {
        self.conn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Run `command`. An error reply is an answer; anything else leaves open
    /// whether the service did what it was told.
    fn obey(&self, command: Command) {
        match command(self) {
            Ok(()) | Err(zbus::Error::MethodError(..)) => {}
            Err(_) => {
                self.tell(LinkEvent::Stale);
            }
        }
    }

    /// Pass `event` on; `false` once nobody listens.
    fn tell(&self, event: LinkEvent) -> bool {
        if matches!(event, LinkEvent::Up | LinkEvent::Down) {
            self.epoch.fetch_add(1, Ordering::SeqCst);
        }
        (self.sink)(event)
    }

    /// Connect, listen, and connect again, until nobody listens.
    fn run(&self) {
        let mut pause = Duration::ZERO;
        loop {
            let began = Instant::now();
            let ended = zbus::block_on(self.listen());
            *self.slot() = None;
            let Err(err) = ended else {
                return;
            };
            if !self.tell(LinkEvent::Down) {
                return;
            }
            // One that held for a while owes nothing to earlier failures.
            if began.elapsed() > RETRY_MAX {
                pause = Duration::ZERO;
            }
            if pause.is_zero() {
                tracing::warn!(%err, name = self.service.name, "no bus connection; retrying");
            }
            pause = next_pause(pause);
            std::thread::sleep(pause);
        }
    }

    /// One connection, from making it to losing it. `Ok` when nobody listens
    /// any more.
    async fn listen(&self) -> zbus::Result<()> {
        let builder = match &self.bus {
            Bus::Session => zbus::connection::Builder::session()?,
            Bus::At(address) => zbus::connection::Builder::address(address.as_str())?,
        };
        let conn = builder.method_timeout(CALL_TIMEOUT).build().await?;
        // Both before the owner is asked for: whatever changes from here on
        // is heard of.
        let mut heard = futures_util::stream::select(
            self.signals(&conn).await?,
            self.owner_changes(&conn).await?,
        );
        let bus = zbus::fdo::DBusProxy::new(&conn).await?;
        let mut owner = match bus.get_name_owner(self.service.name.try_into()?).await {
            Ok(owner) => Some(owner.to_string()),
            Err(zbus::fdo::Error::NameHasNoOwner(_)) => None,
            Err(err) => return Err(err.into()),
        };
        *self.slot() = Some(conn.into());
        if owner.is_some() && !self.tell(LinkEvent::Up) {
            return Ok(());
        }
        while let Some(msg) = heard.next().await {
            let msg = msg?;
            let event = match sort(&msg, self.service.name, owner.as_deref()) {
                Heard::Signal => LinkEvent::Signal(msg),
                Heard::Owner(now) => {
                    owner = now;
                    match owner {
                        Some(_) => LinkEvent::Up,
                        None => LinkEvent::Down,
                    }
                }
                Heard::Nothing => continue,
                Heard::Garbled => {
                    return Err(zbus::Error::Failure(
                        "the bus sent an owner change that does not decode".into(),
                    ));
                }
            };
            if !self.tell(event) {
                return Ok(());
            }
        }
        Err(zbus::Error::Failure("the connection ended".into()))
    }

    /// Every signal on the service's path sent by the name's owner. Any
    /// process on the bus can send one with our path and member, so a rule
    /// without the sender would let one hide a live alert; the bus applies
    /// this one to whoever owns the name at the time, and [`sort`] checks
    /// again.
    ///
    /// Whoever owns the name is trusted as the service (the convention of
    /// every client of such a name): who may own it is for the bus's policy
    /// and the session to say.
    async fn signals(&self, conn: &zbus::Connection) -> zbus::Result<zbus::MessageStream> {
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(self.service.name)?
            .path(self.service.path)?
            .build();
        zbus::MessageStream::for_match_rule(rule, conn, None).await
    }

    /// The bus's word whenever the name changes hands.
    async fn owner_changes(&self, conn: &zbus::Connection) -> zbus::Result<zbus::MessageStream> {
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(BUS)?
            .path("/org/freedesktop/DBus")?
            .interface(BUS)?
            .member("NameOwnerChanged")?
            .arg(0, self.service.name)?
            .build();
        zbus::MessageStream::for_match_rule(rule, conn, None).await
    }
}

/// What one incoming signal is.
#[derive(Debug, PartialEq, Eq)]
enum Heard {
    /// The service's own.
    Signal,
    /// The bus's word that the name changed hands, and to whom.
    Owner(Option<String>),
    /// Not for us, or from an impostor.
    Nothing,
    /// An owner change that does not decode. Who owns the name is then no
    /// longer known: better to start over than to listen to the wrong one.
    Garbled,
}

/// Tell what `msg` is, given the owner of `name` so far. The sender decides,
/// which the bus fills in and no client can forge; never the member alone.
fn sort(msg: &Message, name: &str, owner: Option<&str>) -> Heard {
    let header = msg.header();
    let sender = header.sender().map(|sender| sender.as_str());
    if sender == Some(BUS) {
        if header.member().map(|member| member.as_str()) != Some("NameOwnerChanged") {
            return Heard::Nothing;
        }
        return match msg.body().deserialize::<(&str, &str, &str)>() {
            Ok((changed, _, new)) if changed == name => {
                Heard::Owner((!new.is_empty()).then(|| new.to_owned()))
            }
            Ok(_) => Heard::Nothing,
            Err(_) => Heard::Garbled,
        };
    }
    if sender.is_some() && sender == owner {
        Heard::Signal
    } else {
        tracing::debug!(?sender, "dropping a signal from someone else");
        Heard::Nothing
    }
}

/// Commands run one at a time, in order, on a thread of their own, with a
/// count of those not yet done (so a read can wait for them first).
struct CommandQueue {
    tx: std::sync::mpsc::Sender<Command>,
    pending: Pending,
}

/// How many queued commands have not finished, and a signal when one does.
type Pending = Arc<(Mutex<usize>, Condvar)>;

/// Run one queued command: whatever happens in it, a panic included, it is
/// counted done and the thread lives on to run the next one (a panicking
/// command must not leave every later read waiting out its timeout, nor end
/// every later command).
fn run_command(pending: &Pending, command: impl FnOnce()) {
    /// Counts the command done when dropped, unwinding or not.
    struct Done<'a>(&'a Pending);
    impl Drop for Done<'_> {
        fn drop(&mut self) {
            let (count, changed) = &**self.0;
            if let Ok(mut count) = count.lock() {
                *count = count.saturating_sub(1);
            }
            changed.notify_all();
        }
    }
    let _done = Done(pending);
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(command)).is_err() {
        tracing::error!("a command panicked; the queue carries on");
    }
}

impl CommandQueue {
    fn spawn(line: Arc<Line>) -> Option<Self> {
        let (tx, rx) = std::sync::mpsc::channel::<Command>();
        let pending: Pending = Arc::default();
        let done = Arc::clone(&pending);
        let spawned = std::thread::Builder::new()
            .name("bus-commands".into())
            .spawn(move || {
                // Ends when the link (the only sender) is dropped.
                while let Ok(command) = rx.recv() {
                    run_command(&done, || line.obey(command));
                }
            });
        match spawned {
            Ok(_) => Some(CommandQueue { tx, pending }),
            Err(err) => {
                tracing::warn!(%err, "no command thread; commands will block");
                None
            }
        }
    }

    /// Queue `command`; `Err` gives it back when the thread has gone.
    fn push(&self, command: Command) -> Result<(), Command> {
        let (count, _) = &*self.pending;
        if let Ok(mut count) = count.lock() {
            *count += 1;
        }
        self.tx.send(command).map_err(|err| {
            if let Ok(mut count) = count.lock() {
                *count = count.saturating_sub(1);
            }
            err.0
        })
    }

    /// Wait until every command queued so far has run.
    fn drain(&self) {
        drain(&self.pending, COMMAND_DRAIN_TIMEOUT);
    }
}

/// Wait, at most `limit`, until no command is pending.
fn drain(pending: &Pending, limit: Duration) {
    let (count, changed) = &**pending;
    if let Ok(count) = count.lock() {
        let _ = changed.wait_timeout_while(count, limit, |n| *n > 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAME: &str = "org.example.Service";
    const OWNER: &str = ":1.42";

    fn signal(sender: Option<&str>, member: &str) -> zbus::message::Builder<'static> {
        let builder = Message::signal("/org/example", "org.example.Iface", member.to_owned())
            .expect("a valid signal");
        match sender {
            Some(sender) => builder.sender(sender.to_owned()).expect("a valid sender"),
            None => builder,
        }
    }

    fn sorted(sender: Option<&str>, member: &str, body: (&str, &str, &str)) -> Heard {
        let msg = signal(sender, member).build(&body).expect("builds");
        sort(&msg, NAME, Some(OWNER))
    }

    /// Mutation check: have `sort` go by the member alone, or not compare the
    /// sender with the owner.
    #[test]
    fn only_the_bus_and_the_names_owner_are_heard() {
        let lost = (NAME, OWNER, "");
        assert_eq!(sorted(Some(OWNER), "Anything", lost), Heard::Signal);
        assert_eq!(sorted(Some(":1.66"), "Anything", lost), Heard::Nothing);
        assert_eq!(sorted(None, "Anything", lost), Heard::Nothing);
        let change = "NameOwnerChanged";
        assert_eq!(sorted(Some(BUS), change, lost), Heard::Owner(None));
        assert_eq!(
            sorted(Some(BUS), change, (NAME, "", ":1.50")),
            Heard::Owner(Some(":1.50".into()))
        );
        let other = ("org.example.Other", "", ":1.50");
        assert_eq!(sorted(Some(BUS), change, other), Heard::Nothing);
        assert_eq!(
            sorted(Some(":1.66"), change, lost),
            Heard::Nothing,
            "forged"
        );
        assert_eq!(sorted(Some(BUS), "NameAcquired", lost), Heard::Nothing);
        let garbled = signal(Some(BUS), change).build(&7u32).expect("builds");
        assert_eq!(sort(&garbled, NAME, Some(OWNER)), Heard::Garbled);
        // Unowned, nobody's signal is the service's: not even an unsigned one.
        let nobody = signal(None, "Anything").build(&()).expect("builds");
        assert_eq!(sort(&nobody, NAME, None), Heard::Nothing);
    }

    #[test]
    fn pauses_grow_from_the_first_to_the_longest() {
        let mut pause = Duration::ZERO;
        let pauses: Vec<u128> = std::iter::repeat_with(|| {
            pause = next_pause(pause);
            pause.as_millis()
        })
        .take(7)
        .collect();
        assert_eq!(pauses, [250, 500, 1000, 2000, 4000, 5000, 5000]);
    }

    #[test]
    fn a_panicking_command_is_counted_done_and_the_queue_lives_on() {
        let link = BusLink::new(
            Bus::At("unix:path=/nowhere".into()),
            Service {
                name: NAME,
                path: "/org/example",
            },
            |_| true,
        );
        let ran = Arc::new(Mutex::new(false));
        let later = Arc::clone(&ran);
        link.command("panic", |_| panic!("a zbus bug"));
        link.command("later", move |_| {
            *later.lock().expect("flag") = true;
            Ok(())
        });
        let commands = link.commands.as_ref().expect("a command thread");
        let started = Instant::now();
        drain(&commands.pending, Duration::from_secs(5));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(*commands.pending.0.lock().expect("count"), 0);
        assert!(
            *ran.lock().expect("flag"),
            "the command after the panic ran"
        );
    }

    /// Mutation check: have `obey` run whatever it is given, or report an
    /// error reply as `Stale` (a refused command would be repeated forever).
    #[test]
    fn a_command_without_an_answer_is_reported_and_one_for_another_owner_dropped() {
        let (tx, rx) = std::sync::mpsc::channel();
        let link = BusLink::new(
            Bus::At("unix:path=/nowhere".into()),
            Service {
                name: NAME,
                path: "/org/example",
            },
            move |event| tx.send(matches!(event, LinkEvent::Stale)).is_ok(),
        );
        let settle = || {
            link.commands.as_ref().expect("a command thread").drain();
            rx.try_iter().collect::<Vec<bool>>()
        };
        // Not connected.
        link.command("lost", |line| line.call("org.example", "Do", &()).map(drop));
        assert_eq!(settle(), [true]);
        link.command("refused", |_| {
            let name = "org.example.Refused".try_into().expect("a valid name");
            let msg = signal(None, "Any").build(&()).expect("builds");
            Err(zbus::Error::MethodError(name, None, msg))
        });
        assert!(settle().is_empty(), "refused is an answer");
        // Another owner takes over while a command waits its turn.
        let (go, wait) = std::sync::mpsc::channel::<()>();
        link.command("slow", move |_| {
            let _ = wait.recv();
            Ok(())
        });
        let ran = Arc::new(Mutex::new(false));
        let late = Arc::clone(&ran);
        link.command("late", move |_| {
            *late.lock().expect("flag") = true;
            Ok(())
        });
        link.line.tell(LinkEvent::Up);
        go.send(()).expect("the slow command waits");
        assert_eq!(settle(), [false]);
        assert!(!*ran.lock().expect("flag"), "meant for the last owner");
    }
}
