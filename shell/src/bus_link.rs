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
//!   command got no answer, so whether it was carried out is not known; or it
//!   was dropped, behind too many others.
//!
//! A call goes to the process that owns the name when its turn comes, by that
//! process's own address on the bus. Not by the name: the bus may start a
//! program to answer to that, and it need not be the one that has just gone.
//! With no owner there is no call. The owner may still be another process than
//! the caller had in mind, so what a command says must hold for any: see
//! `icedtea_contract::NotificationKey`.
//!
//! What to do with an `Up` or a `Stale` (read the service's state again) is
//! the owner's to decide; for notifications see `notif_view::Forwarder`.
//! Nothing here is about notifications: the name, path and signals are the
//! owner's, so the shell's other clients can move onto it.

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

/// The most commands waiting their turn: room for one about each of the 200
/// notifications there can be, twice over (all of one daemon's holds let go
/// of, and all of the next one's taken), and clicks besides. More wait only for
/// a service that has stopped answering.
const MAX_COMMANDS: usize = 512;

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
    /// A command got no answer, or was not sent.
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
    commands: CommandQueue,
}

/// What the link's threads share: the connection, as it is right now.
pub struct Line {
    bus: Bus,
    service: Service,
    /// How long one call may take.
    patience: Duration,
    sink: Sink,
    peer: Mutex<Option<Peer>>,
}

/// The process that owns the service's name, and the connection to it.
#[derive(Clone)]
struct Peer {
    conn: icedtea_bus::Connection,
    /// Its own name on the bus.
    owner: String,
}

/// One command: what it calls, and whether that worked.
type Command = Box<dyn FnOnce(&Line) -> zbus::Result<()> + Send>;

impl BusLink {
    /// A link to `service`, not connected before [`BusLink::connect`].
    ///
    /// # Errors
    /// When its command thread cannot be started.
    pub fn new(
        bus: Bus,
        service: Service,
        sink: impl Fn(LinkEvent) -> bool + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        Self::patient(bus, service, CALL_TIMEOUT, sink)
    }

    /// [`BusLink::new`], whose calls wait for up to `patience` for their reply: for a service of
    /// which one thing takes that long.
    ///
    /// # Errors
    /// As [`BusLink::new`].
    pub fn patient(
        bus: Bus,
        service: Service,
        patience: Duration,
        sink: impl Fn(LinkEvent) -> bool + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        let line = Arc::new(Line {
            bus,
            service,
            patience,
            sink: Box::new(sink),
            peer: Mutex::new(None),
        });
        Ok(BusLink {
            commands: CommandQueue::spawn(Arc::clone(&line))?,
            line,
        })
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
        A: serde::Serialize + zbus::DynamicType,
        T: for<'d> serde::Deserialize<'d> + zbus::Type,
    {
        self.read_within(self.line.patience, iface, member, args)
    }

    /// [`BusLink::read`], for which the service has at most `limit`.
    ///
    /// # Errors
    /// As [`BusLink::read`].
    pub fn read_within<A, T>(
        &self,
        limit: Duration,
        iface: &str,
        member: &str,
        args: &A,
    ) -> zbus::Result<T>
    where
        A: serde::Serialize + zbus::DynamicType,
        T: for<'d> serde::Deserialize<'d> + zbus::Type,
    {
        self.commands.drain();
        let answer = self.line.call_within(limit, iface, member, args)?;
        answer.body().deserialize()
    }

    /// Queue `command` and return at once. Commands run one at a time, in
    /// order, on a thread of their own; a failure is logged there, and one
    /// for want of an answer is a [`LinkEvent::Stale`]. So is one there is no
    /// room for ([`MAX_COMMANDS`]), which is dropped: `false`.
    pub fn command(
        &self,
        what: &'static str,
        command: impl FnOnce(&Line) -> zbus::Result<()> + Send + 'static,
    ) -> bool {
        let queued = self.commands.push(Box::new(move |line| {
            let done = command(line);
            if let Err(err) = &done {
                tracing::warn!(?err, what, "a command failed");
            }
            done
        }));
        if !queued {
            tracing::warn!(what, "too many commands are waiting; dropped");
            self.line.tell(LinkEvent::Stale);
        }
        queued
    }

    /// Do something on a thread of its own, now: what takes long, and must not keep the commands
    /// waiting.
    ///
    /// # Errors
    /// When that thread cannot be started.
    pub fn aside(&self, work: impl FnOnce(&Line) + Send + 'static) -> std::io::Result<()> {
        let line = Arc::clone(&self.line);
        let thread = std::thread::Builder::new().name("bus-aside".into());
        thread.spawn(move || work(&line)).map(drop)
    }
}

impl Line {
    /// Call a method of the process that owns the service's name now.
    ///
    /// # Errors
    /// As [`BusLink::read`]; `NotConnected` when there is none.
    pub fn call<A>(&self, iface: &str, member: &str, args: &A) -> zbus::Result<Message>
    where
        A: serde::Serialize + zbus::DynamicType,
    {
        self.call_within(self.patience, iface, member, args)
    }

    fn call_within<A>(
        &self,
        limit: Duration,
        iface: &str,
        member: &str,
        args: &A,
    ) -> zbus::Result<Message>
    where
        A: serde::Serialize + zbus::DynamicType,
    {
        let peer = self.peer().clone();
        let Some(Peer { conn, owner }) = peer else {
            return Err(std::io::Error::from(std::io::ErrorKind::NotConnected).into());
        };
        let path = self.service.path;
        let call = conn
            .inner()
            .call_method(Some(owner.as_str()), path, Some(iface), member, args);
        icedtea_bus::within(limit, call)
            .unwrap_or_else(|| Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into()))
    }

    /// The peer's slot. Nothing panics with it locked.
    fn peer(&self) -> std::sync::MutexGuard<'_, Option<Peer>> {
        self.peer.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The name is `owner`'s now. Known to [`Line::call`] before anyone is told
    /// ([`Line::tell`]), and may so call.
    fn owned_by(&self, conn: &zbus::Connection, owner: Option<&str>) {
        *self.peer() = owner.map(|owner| Peer {
            conn: conn.clone().into(),
            owner: owner.to_owned(),
        });
    }

    /// Run `command`. An error reply is an answer; anything else leaves open
    /// whether the service did what it was told.
    fn obey(&self, command: Command) {
        if command(self).is_err_and(|err| icedtea_bus::answered(&err).is_none()) {
            self.tell(LinkEvent::Stale);
        }
    }

    /// Pass `event` on; `false` once nobody listens.
    fn tell(&self, event: LinkEvent) -> bool {
        (self.sink)(event)
    }

    /// Connect, listen, and connect again, until nobody listens.
    fn run(&self) {
        let mut pause = Duration::ZERO;
        loop {
            let began = Instant::now();
            let ended = icedtea_bus::block_on(self.listen());
            *self.peer() = None;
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
            Bus::Session => zbus::connection::Builder::session(),
            Bus::At(address) => zbus::connection::Builder::address(address.as_str()),
        };
        let conn = icedtea_bus::build_shared(builder.method_timeout(self.patience)).await?;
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
        self.owned_by(&conn, owner.as_deref());
        if owner.is_some() && !self.tell(LinkEvent::Up) {
            return Ok(());
        }
        while let Some(msg) = heard.next().await {
            let msg = msg?;
            let event = match sort(&msg, self.service.name, owner.as_deref()) {
                Heard::Signal => LinkEvent::Signal(msg),
                Heard::Owner(now) => {
                    owner = now;
                    self.owned_by(&conn, owner.as_deref());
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
            .sender(self.service.name)
            .path(self.service.path)
            .build()?;
        zbus::MessageStream::for_match_rule(rule, conn, None).await
    }

    /// The bus's word whenever the name changes hands.
    async fn owner_changes(&self, conn: &zbus::Connection) -> zbus::Result<zbus::MessageStream> {
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(BUS)
            .path("/org/freedesktop/DBus")
            .interface(BUS)
            .member("NameOwnerChanged")
            .arg(0, self.service.name)
            .build()?;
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
/// count of them (so a read can wait for those before it).
struct CommandQueue {
    tx: std::sync::mpsc::SyncSender<Command>,
    pending: Pending,
}

/// How many commands were queued so far and how many have finished, and a
/// signal when one does.
type Pending = Arc<(Mutex<(u64, u64)>, Condvar)>;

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
                count.1 += 1;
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
    fn spawn(line: Arc<Line>) -> std::io::Result<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Command>(MAX_COMMANDS);
        let pending: Pending = Arc::default();
        let done = Arc::clone(&pending);
        std::thread::Builder::new()
            .name("bus-commands".into())
            .spawn(move || {
                // Ends when the link (the only sender) is dropped.
                while let Ok(command) = rx.recv() {
                    run_command(&done, || line.obey(command));
                }
            })?;
        Ok(CommandQueue { tx, pending })
    }

    /// Queue `command`, if there is room.
    fn push(&self, command: Command) -> bool {
        let (count, _) = &*self.pending;
        let Ok(mut count) = count.lock() else {
            return false;
        };
        // Counted before its turn can come: that takes the same lock.
        let queued = self.tx.try_send(command).is_ok();
        count.0 += u64::from(queued);
        queued
    }

    /// Wait until every command queued so far has run.
    fn drain(&self) {
        drain(&self.pending, COMMAND_DRAIN_TIMEOUT);
    }
}

/// Wait, at most `limit`, until every command queued before now has finished.
/// They do so in order.
fn drain(pending: &Pending, limit: Duration) {
    let (count, changed) = &**pending;
    if let Ok(count) = count.lock() {
        let last = count.0;
        let _ = changed.wait_timeout_while(count, limit, |(_, done)| *done < last);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAME: &str = "org.example.Service";
    const OWNER: &str = ":1.42";

    fn signal(sender: Option<&str>, member: &str) -> zbus::message::Builder<'static> {
        let builder = Message::signal("/org/example", "org.example.Iface", member.to_owned());
        match sender {
            Some(sender) => builder.sender(sender.to_owned()),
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

    fn link(sink: impl Fn(LinkEvent) -> bool + Send + Sync + 'static) -> BusLink {
        let service = Service {
            name: NAME,
            path: "/org/example",
        };
        BusLink::new(Bus::At("unix:path=/nowhere".into()), service, sink).expect("a thread")
    }

    #[test]
    fn a_panicking_command_is_counted_done_and_the_queue_lives_on() {
        let link = link(|_| true);
        let ran = Arc::new(Mutex::new(false));
        let later = Arc::clone(&ran);
        // Without a backtrace, which takes seconds on a busy machine.
        link.command("panic", |_| {
            std::panic::resume_unwind(Box::new("a zbus bug"))
        });
        link.command("later", move |_| {
            *later.lock().expect("flag") = true;
            Ok(())
        });
        let started = Instant::now();
        drain(&link.commands.pending, Duration::from_secs(5));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(*link.commands.pending.0.lock().expect("count"), (2, 2));
        assert!(
            *ran.lock().expect("flag"),
            "the command after the panic ran"
        );
    }

    /// Mutation check: have `drain` wait for all that is queued by then.
    #[test]
    fn a_read_waits_for_the_commands_before_it_alone() {
        let link = Arc::new(link(|_| true));
        let (go, wait) = std::sync::mpsc::channel::<()>();
        link.command("before", move |_| {
            let _ = wait.recv();
            Ok(())
        });
        let (drained, done) = std::sync::mpsc::channel();
        let reader = Arc::clone(&link);
        std::thread::spawn(move || {
            reader.commands.drain();
            let _ = drained.send(());
        });
        let early = done.recv_timeout(Duration::from_millis(200));
        assert!(early.is_err(), "it waits for the one before it");
        let (later, held) = std::sync::mpsc::channel::<()>();
        link.command("after", move |_| {
            let _ = held.recv();
            Ok(())
        });
        go.send(()).expect("the first command waits");
        done.recv_timeout(Duration::from_secs(10))
            .expect("and not for the one after");
        drop(later);
    }

    /// Mutation check: report an error reply as `Stale` (a refused command
    /// would be repeated forever), or say nothing of a dropped one.
    #[test]
    fn a_command_without_an_answer_is_reported_and_so_is_one_too_many() {
        let (tx, rx) = std::sync::mpsc::channel();
        let link = link(move |event| tx.send(matches!(event, LinkEvent::Stale)).is_ok());
        let settle = || {
            link.commands.drain();
            rx.try_iter().collect::<Vec<bool>>()
        };
        // Not connected.
        link.command("lost", |line| line.call("org.example", "Do", &()).map(drop));
        assert_eq!(settle(), [true]);
        link.command("refused", |_| {
            let call = Message::method_call("/", "Do").build(&()).expect("builds");
            let name = "org.freedesktop.DBus.Error.AccessDenied";
            let answer = Message::error(&call.header(), name).build(&());
            Err(zbus::Error::from(answer.expect("builds")))
        });
        assert!(settle().is_empty(), "refused is an answer");
        // One that takes its time, and more behind it than there is room for.
        let (started, running) = std::sync::mpsc::channel();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        link.command("slow", move |_| {
            let _ = started.send(());
            let _ = wait.recv();
            Ok(())
        });
        running.recv().expect("its turn");
        let ran = Arc::new(Mutex::new(0));
        for _ in 0..MAX_COMMANDS + 3 {
            let ran = Arc::clone(&ran);
            link.command("late", move |_| {
                *ran.lock().expect("count") += 1;
                Ok(())
            });
        }
        go.send(()).expect("the slow command waits");
        assert_eq!(settle(), [true; 3]);
        assert_eq!(*ran.lock().expect("count"), MAX_COMMANDS);
    }
}
