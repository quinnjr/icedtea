//! The machine does not sleep with the desktop on its screens.
//!
//! The session daemon asks for the lock before sleep, and holds sleep until it is
//! there. But it may be down just then, or its locker slow. The compositor is
//! always there, or there is nothing to see. So it holds sleep as well, until the
//! desktop is off every screen, and if nobody else has locked in time it takes the
//! lock itself. The locker that comes later takes it over.
//!
//! It does not if the policy says not to lock before sleep, or knows of no locker to
//! unlock it with. As long as the policy could not be read, it locks: to have to log
//! out, for whom has no locker, costs less than an open desktop for whom has one.

use std::num::NonZeroU32;
use std::os::fd::OwnedFd as StdOwnedFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crossbeam_channel::{RecvTimeoutError, Sender};
use icedtea_bus::{Connection, MessageIterator};
use icedtea_registry::{Registry, RegistryError, bus};
use icedtea_registry_schema::power::{
    INHIBIT_DELAY_MAX, Policy, backoff, is_damage, own_lock_after,
};
use icedtea_registry_schema::{Power, connect};
use zbus::fdo::DBusProxy;
use zbus::{MatchRule, Message, OwnedFd, OwnedVariant, message};

use crate::dbus::DbCommand;

const LOGIND: &str = "org.freedesktop.login1";
const LOGIND_PATH: &str = "/org/freedesktop/login1";
const MANAGER: &str = "org.freedesktop.login1.Manager";
/// How long to hold sleep. logind lets go after 5 s by itself, or sooner if it is set so:
/// to let go before that as well would only have the desktop on the screen for longer.
const HOLD: Duration = Duration::from_secs(4);
const POLL: Duration = Duration::from_millis(50);
/// How long the loop gets to answer.
const ANSWER: Duration = Duration::from_millis(500);
/// How long logind may take to let us hold sleep before that is worth a warning.
const SILENCE: Duration = Duration::from_secs(5);
/// How long to wait before connecting to the system bus again.
const RECONNECT: Duration = Duration::from_secs(10);

/// The compositor's loop, from another thread.
pub(crate) struct Loop {
    commands: Sender<DbCommand>,
    wake: UnixStream,
}

impl Loop {
    pub(crate) fn new(commands: Sender<DbCommand>, wake: UnixStream) -> Self {
        Self { commands, wake }
    }

    /// Whether it is there still.
    pub(crate) fn send(&self, command: DbCommand) -> bool {
        let is_there = self.commands.send(command).is_ok();
        crate::backend::wake(&self.wake);
        is_there
    }

    fn ask<T>(&self, command: impl FnOnce(Sender<T>) -> DbCommand) -> Option<T> {
        let (reply, answer) = crossbeam_channel::bounded(1);
        self.send(command(reply));
        answer.recv_timeout(ANSWER).ok()
    }
}

/// Hold sleep from here on, for the compositor at `socket`.
pub(crate) fn guard(ask: Loop, socket: &str, registry: Option<Registry>) {
    let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR") else {
        return;
    };
    let socket = Path::new(&runtime_dir).join(socket);
    let policy = Arc::new(Mutex::new(None::<Power>));
    let known = Arc::clone(&policy);
    let reload = ask.commands.clone();
    let wake = ask.wake.try_clone();
    let followed = icedtea_registry_schema::power::follow(registry, connect, move |policy| {
        if let Some(is_damaged) = is_locker_damaged(&policy) {
            let _ = reload.send(DbCommand::LockerDamaged(is_damaged));
            if let Ok(wake) = &wake {
                crate::backend::wake(wake);
            }
        }
        learn(&known, policy);
    });
    if let Err(err) = followed {
        tracing::error!(%err, "cannot follow whether to lock before sleep");
    }
    let guarding = std::thread::Builder::new()
        .name("icedtea-sleep".to_string())
        .spawn(move || {
            let mut said = String::new();
            let mut delay_max = INHIBIT_DELAY_MAX;
            loop {
                let system = bus::connect_shared(zbus::connection::Builder::system(), bus::PATIENCE);
                let held = system
                    .and_then(|system| hold_sleep(&system, &ask, &socket, &policy, &mut delay_max));
                if let Err(err) = held {
                    // Nobody says any more when sleep is over.
                    ask.send(DbCommand::Sleeping(None));
                    // There may be no system bus at all, which is said once.
                    let text = err.to_string();
                    if text != said {
                        tracing::warn!(%err, "cannot hold sleep until the desktop is hidden; trying again");
                        said = text;
                    }
                    // It took long enough.
                    if bus::is_timeout(&err) {
                        continue;
                    }
                }
                std::thread::sleep(RECONNECT);
            }
        });
    if let Err(err) = guarding {
        tracing::error!(%err, "sleep will not wait for this compositor");
    }
}

/// What logind was asked for and has not answered yet, by what the answers refer to.
/// Nothing waits for them but the loop that hears of sleep as well: one that is late is as
/// good as any, unless it is no longer waited for.
#[derive(Default)]
struct Asked {
    inhibitor: Option<NonZeroU32>,
    delay_max: Option<NonZeroU32>,
}

impl Asked {
    /// Ask it to hold sleep, and how long it lets us.
    fn send(system: &Connection) -> zbus::Result<Self> {
        let what = (
            "sleep",
            "icedtea-compositor",
            "Hide the desktop before sleep",
            "delay",
        );
        let inhibit = Message::method_call(LOGIND_PATH, "Inhibit")
            .destination(LOGIND)
            .interface(MANAGER)
            .build(&what)?;
        let get = Message::method_call(LOGIND_PATH, "Get")
            .destination(LOGIND)
            .interface("org.freedesktop.DBus.Properties")
            .build(&(MANAGER, "InhibitDelayMaxUSec"))?;
        system.send(&inhibit)?;
        system.send(&get)?;
        Ok(Self {
            inhibitor: Some(inhibit.primary_header().serial_num()),
            delay_max: Some(get.primary_header().serial_num()),
        })
    }
}

/// What `reply` answers, if that is no error.
fn answer(reply: &Message) -> zbus::Result<message::Body> {
    match reply.message_type() {
        message::Type::Error => Err(reply.clone().into()),
        _ => Ok(reply.body()),
    }
}

/// Hold it for as long as the system bus is there. `delay_max` is how long logind waits, as
/// far as is known.
fn hold_sleep(
    system: &Connection,
    ask: &Loop,
    socket: &Path,
    policy: &Mutex<Option<Power>>,
    delay_max: &mut Duration,
) -> zbus::Result<()> {
    let bus = system.wait(DBusProxy::new(system.inner()))?;
    system.wait(
        bus.add_match_rule(
            MatchRule::builder()
                .msg_type(message::Type::Signal)
                .sender(LOGIND)
                .interface(MANAGER)
                .member("PrepareForSleep")
                .build()?,
        ),
    )?;
    // Whoever restarts logind has it forget who holds it.
    system.wait(
        bus.add_match_rule(
            MatchRule::builder()
                .msg_type(message::Type::Signal)
                .sender("org.freedesktop.DBus")
                .interface("org.freedesktop.DBus")
                .member("NameOwnerChanged")
                .arg(0, LOGIND)
                .build()?,
        ),
    )?;
    let messages = MessageIterator::from(system);
    let mut asked = Asked::send(system)?;
    let mut held: Option<StdOwnedFd> = None;
    // How often it refused, and when to ask again, or to say that there is no answer.
    let mut refusals = 0;
    let mut due = Some(Instant::now() + SILENCE);
    // Anyone may send anything to us, but not in the name of logind.
    let mut logind = match system.wait(bus.get_name_owner(LOGIND.try_into()?)) {
        Ok(owner) => Some(owner.to_string()),
        Err(zbus::fdo::Error::NameHasNoOwner(_)) => None,
        Err(err) => return Err(err.into()),
    };
    let (forward, received) = crossbeam_channel::unbounded();
    std::thread::Builder::new()
        .name("icedtea-sleep-bus".to_string())
        .spawn(move || {
            // Ends with the connection.
            for message in messages {
                if forward.send(message).is_err() {
                    return;
                }
            }
        })?;
    loop {
        let next = match due {
            Some(due) => received.recv_deadline(due),
            None => received.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        let message = match next {
            Ok(message) => message?,
            Err(RecvTimeoutError::Timeout) if asked.inhibitor.is_some() => {
                tracing::warn!("logind does not answer; until it does, sleep does not wait");
                due = None;
                continue;
            }
            Err(RecvTimeoutError::Timeout) => {
                asked = Asked::send(system)?;
                due = Some(Instant::now() + SILENCE);
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let header = message.header();
        // The bus lets only who was asked answer, and once. But a signal, which anyone may
        // send us, can say as well that it is a reply.
        if matches!(
            header.message_type(),
            message::Type::MethodReturn | message::Type::Error
        ) {
            let to = header.reply_serial();
            // Neither if it is too late: sleep is under way, and must not wait for us any more.
            if to.is_some() && to == asked.inhibitor {
                (asked.inhibitor, due) = (None, None);
                match answer(&message).and_then(|body| body.deserialize::<OwnedFd>()) {
                    Ok(inhibitor) => {
                        held = Some(inhibitor.into());
                        refusals = 0;
                    }
                    Err(err) => {
                        let wait = backoff(refusals);
                        if refusals == 0 {
                            tracing::error!(%err, "cannot hold sleep until the desktop is hidden; trying again");
                        }
                        refusals += 1;
                        due = Some(Instant::now() + wait);
                    }
                }
            } else if to.is_some() && to == asked.delay_max {
                asked.delay_max = None;
                let max = answer(&message)
                    .and_then(|body| body.deserialize::<OwnedVariant>())
                    .and_then(u64::try_from);
                match max {
                    Ok(max) => *delay_max = Duration::from_micros(max),
                    // What it said before still holds. Without a logind this was said above.
                    Err(err) if held.is_some() => {
                        tracing::warn!(%err, "logind does not say how long it waits before sleep");
                    }
                    Err(_) => {}
                }
            }
            continue;
        }
        if header.message_type() != message::Type::Signal {
            continue;
        }
        let sender = header.sender().map(|sender| sender.as_str());
        match header.member().map(|member| member.as_str()) {
            Some("PrepareForSleep") if sender.is_some() && sender == logind.as_deref() => {
                match message.body().deserialize::<bool>() {
                    Ok(true) => {
                        let wanted = || {
                            let policy = policy.lock().unwrap_or_else(PoisonError::into_inner);
                            is_wanted(policy.as_ref())
                        };
                        (asked, due) = (Asked::default(), None);
                        let lock_after = own_lock_after(*delay_max);
                        // Before anyone is told that it is locked, who could unlock then.
                        let takes = wanted().then(|| sleep_takes(*delay_max));
                        ask.send(DbCommand::Sleeping(takes));
                        hide_desktop(ask, lock_after, wanted, || crate::lock::take(socket));
                        drop(held.take());
                    }
                    Ok(false) => {
                        ask.send(DbCommand::Sleeping(None));
                        (asked, due) = (Asked::send(system)?, Some(Instant::now() + SILENCE));
                        refusals = 0;
                    }
                    Err(err) => tracing::warn!(%err, "logind said something else"),
                }
            }
            Some("NameOwnerChanged") if sender == Some("org.freedesktop.DBus") => {
                let owner = message.body().deserialize::<(String, String, String)>();
                if let Ok((name, _, new)) = owner
                    && name == LOGIND
                {
                    // It does not say any more that sleep is over.
                    ask.send(DbCommand::Sleeping(None));
                    if !new.is_empty() {
                        (asked, due) = (Asked::send(system)?, Some(Instant::now() + SILENCE));
                        refusals = 0;
                    }
                    logind = Some(new);
                }
            }
            _ => {}
        }
    }
    Err(zbus::Error::Failure("the system bus is gone".to_string()))
}

/// Take in what was read of the policy.
fn learn(known: &Mutex<Option<Power>>, policy: Result<Policy, RegistryError>) {
    let mut known = known.lock().unwrap_or_else(PoisonError::into_inner);
    match policy {
        Ok(Policy { power, damaged }) => {
            if !damaged.is_empty() {
                tracing::warn!(?damaged, "damaged lock settings; locking all the same");
            }
            *known = Some(power);
        }
        // There may be a locker, so it does not count as there being none.
        Err(err) if is_damage(&err) => {
            tracing::warn!(%err, "cannot read which locker there is");
            *known = None;
        }
        // What was known before still holds.
        Err(err) => {
            tracing::warn!(%err, "cannot read whether to lock before sleep");
        }
    }
}

/// Whether there is no locker because what names it is damaged, if that is known.
fn is_locker_damaged(policy: &Result<Policy, RegistryError>) -> Option<bool> {
    match policy {
        Ok(_) => Some(false),
        Err(err) => is_damage(err).then_some(true),
    }
}

/// How long the machine is awake at most from when sleep was announced until it is over, if
/// logind waits for `delay_max` before it. Others may hold it up for all of that.
fn sleep_takes(delay_max: Duration) -> Duration {
    const LEAST: Duration = Duration::from_secs(60);
    const MOST: Duration = Duration::from_secs(24 * 60 * 60);
    let after = Duration::from_secs(30);
    delay_max.saturating_add(after).clamp(LEAST, MOST)
}

/// Whether to lock before sleep by this policy, `None` if it is not known.
fn is_wanted(policy: Option<&Power>) -> bool {
    policy.is_none_or(|power| power.lock_before_sleep && power.can_lock())
}

/// Return once the desktop is off every screen, or there is no point in waiting
/// for it. `lock` is for if nobody else does it for `lock_after`, and `wanted` whether to,
/// which may become known meanwhile.
fn hide_desktop(
    ask: &Loop,
    lock_after: Duration,
    wanted: impl Fn() -> bool,
    lock: impl Fn() -> std::io::Result<()>,
) {
    let announced = Instant::now();
    let mut tried = false;
    while announced.elapsed() < HOLD {
        if ask.ask(|reply| DbCommand::SessionLocked { reply }) == Some(true) {
            return;
        }
        let screen = ask.ask(|reply| DbCommand::LockScreen { reply });
        if let Some((false, _)) = screen {
            if !wanted() {
                return;
            }
            if !tried && announced.elapsed() >= lock_after {
                tried = true;
                tracing::warn!("nobody locked the session before sleep; the compositor does");
                let own = |expected| ask.ask(|reply| DbCommand::OwnLock { expected, reply });
                own(true);
                if let Err(err) = lock() {
                    tracing::error!(%err, "cannot lock the session before sleep");
                }
                own(false);
            }
        }
        std::thread::sleep(POLL);
    }
    tracing::error!("the machine sleeps with the desktop on a screen");
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use icedtea_contract::LockScreenState;

    use super::*;

    /// Run [`hide_desktop`] against a loop that says `locked` after so long, and
    /// return how long it took and how often it locked.
    fn hidden(wanted: bool, locked_after: Option<Duration>) -> (Duration, usize) {
        let (commands, received) = crossbeam_channel::unbounded();
        let (wake, _held) = UnixStream::pair().expect("pair");
        let locks = Arc::new(AtomicUsize::new(0));
        let own = Arc::clone(&locks);
        let started = Instant::now();
        std::thread::spawn(move || {
            for command in received {
                let locked = locked_after.is_some_and(|after| started.elapsed() >= after)
                    || own.load(Ordering::SeqCst) > 0;
                match command {
                    DbCommand::SessionLocked { reply } => {
                        let _ = reply.send(locked);
                    }
                    DbCommand::LockScreen { reply } => {
                        let _ = reply.send((locked, LockScreenState::Absent));
                    }
                    DbCommand::OwnLock { reply, .. } => {
                        let _ = reply.send(());
                    }
                    other => panic!("{other:?}"),
                }
            }
        });
        hide_desktop(
            &Loop::new(commands, wake),
            own_lock_after(INHIBIT_DELAY_MAX),
            || wanted,
            || {
                locks.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        );
        (started.elapsed(), locks.load(Ordering::SeqCst))
    }

    #[test]
    fn the_compositor_locks_only_if_nobody_else_does() {
        let (took, locks) = hidden(true, Some(Duration::from_millis(300)));
        assert_eq!(locks, 0);
        assert!(took >= Duration::from_millis(300), "{took:?}");
        let (took, locks) = hidden(true, None);
        assert_eq!(locks, 1);
        assert!(
            took >= own_lock_after(INHIBIT_DELAY_MAX) && took < HOLD,
            "{took:?}"
        );
    }

    /// What logind does with a request.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Does {
        Grants,
        Refuses,
        Stalls,
        /// It grants it so much later.
        Dawdles(Duration),
    }

    /// A logind that does this with each request for an inhibitor, the last of it from
    /// then on, and says that it waits for so many µs, or stalls when it is asked that.
    struct FakeLogind {
        does: Mutex<Vec<Does>>,
        delay_max: Arc<Mutex<Option<u64>>>,
        /// The other end of what it handed out.
        inhibited: Sender<(Does, UnixStream)>,
        /// Each time that it is asked how long it waits.
        asked: Sender<()>,
    }

    #[zbus::interface(name = "org.freedesktop.login1.Manager")]
    impl FakeLogind {
        async fn inhibit(
            &self,
            _what: &str,
            _who: &str,
            _why: &str,
            _mode: &str,
        ) -> zbus::fdo::Result<OwnedFd> {
            let does = {
                let mut does = self.does.lock().expect("what it does");
                if does.len() > 1 {
                    does.remove(0)
                } else {
                    does[0]
                }
            };
            let (ours, theirs) = UnixStream::pair().expect("a pair");
            let _ = self.inhibited.send((does, ours));
            match does {
                Does::Grants => {}
                Does::Refuses => return Err(zbus::fdo::Error::Failed("in progress".into())),
                Does::Stalls => std::future::pending().await,
                Does::Dawdles(time) => std::thread::sleep(time),
            }
            Ok(StdOwnedFd::from(theirs).into())
        }

        #[zbus(property, name = "InhibitDelayMaxUSec")]
        async fn inhibit_delay_max_usec(&self) -> u64 {
            let max = *self.delay_max.lock().expect("the delay");
            let _ = self.asked.send(());
            match max {
                Some(max) => max,
                None => std::future::pending().await,
            }
        }
    }

    const PATIENCE: Duration = Duration::from_secs(10);

    /// [`hold_sleep`] on a bus of its own, for a session that nobody locks.
    struct Guarded {
        logind: Connection,
        delay_max: Arc<Mutex<Option<u64>>>,
        inhibited: crossbeam_channel::Receiver<(Does, UnixStream)>,
        asked: crossbeam_channel::Receiver<()>,
        /// When it took the lock itself.
        locked: crossbeam_channel::Receiver<Instant>,
        /// How long it said that sleep takes, if it is near.
        sleeping: crossbeam_channel::Receiver<Option<Duration>>,
        /// The name of the one that is guarded, on the bus.
        guard: String,
        log: Log,
        bus: crate::dbus::tests::PrivateBus,
    }

    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("the log").extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Guarded {
        fn new(does: &[Does], delay_max: Option<u64>) -> Option<Self> {
            let Some(bus) = crate::dbus::tests::PrivateBus::spawn() else {
                eprintln!("LEXSKIP: no dbus-daemon");
                return None;
            };
            let connect = || zbus::connection::Builder::address(bus.address.as_str());
            let (given, inhibited) = crossbeam_channel::unbounded();
            let (asks, asked) = crossbeam_channel::unbounded();
            let delay_max = Arc::new(Mutex::new(delay_max));
            let fake = FakeLogind {
                does: Mutex::new(does.to_vec()),
                delay_max: Arc::clone(&delay_max),
                inhibited: given,
                asked: asks,
            };
            let logind = connect().serve_at(LOGIND_PATH, fake).name(LOGIND);
            let logind = icedtea_bus::connect(logind).expect("a logind");
            let system = icedtea_bus::connect(connect()).expect("a client");
            let guard = system.unique_name().expect("a name").to_string();
            let log = Log::default();
            let sink = log.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_writer(move || sink.clone())
                .finish();
            let (commands, received) = crossbeam_channel::unbounded();
            let (wake, held) = UnixStream::pair().expect("pair");
            std::thread::spawn(move || {
                let nowhere = Path::new("/nonexistent/wayland");
                let ask = Loop::new(commands, wake);
                let mut delay_max = INHIBIT_DELAY_MAX;
                tracing::subscriber::with_default(subscriber, || {
                    hold_sleep(&system, &ask, nowhere, &Mutex::new(None), &mut delay_max)
                })
            });
            let (took, locked) = crossbeam_channel::unbounded();
            let (said, sleeping) = crossbeam_channel::unbounded();
            std::thread::spawn(move || {
                let _held = held;
                // Off the screens once it is locked, until the next time.
                let mut is_locked = false;
                for command in received {
                    match command {
                        DbCommand::SessionLocked { reply } => {
                            let _ = reply.send(std::mem::take(&mut is_locked));
                        }
                        DbCommand::LockScreen { reply } => {
                            let _ = reply.send((false, LockScreenState::Absent));
                        }
                        DbCommand::OwnLock { expected, reply } => {
                            if expected {
                                let _ = took.send(Instant::now());
                            }
                            is_locked = true;
                            let _ = reply.send(());
                        }
                        DbCommand::Sleeping(takes) => {
                            let _ = said.send(takes);
                        }
                        other => panic!("{other:?}"),
                    }
                }
            });
            Some(Self {
                logind,
                delay_max,
                inhibited,
                asked,
                locked,
                sleeping,
                guard,
                log,
                bus,
            })
        }

        /// The next request, which gets this.
        fn inhibited(&self, does: Does) -> UnixStream {
            let (did, ours) = self.inhibited.recv_timeout(PATIENCE).expect("a request");
            assert_eq!(did, does);
            ours
        }

        /// Wait until logind was asked how long it waits, and has said so, unless it stalls. What
        /// it announces after that arrives after that.
        fn has_heard_of_the_delay(&self) {
            let asked = || self.asked.recv_timeout(PATIENCE).expect("the question");
            asked();
            if self.delay_max.lock().expect("the delay").is_none() {
                return;
            }
            // Who asks next is answered next.
            let address = zbus::connection::Builder::address(self.bus.address.as_str());
            let other = icedtea_bus::connect(address).expect("a client");
            let properties = Some("org.freedesktop.DBus.Properties");
            let what = (MANAGER, "InhibitDelayMaxUSec");
            other
                .call_method(Some(LOGIND), LOGIND_PATH, properties, "Get", &what)
                .expect("the delay");
            asked();
        }

        fn announce(&self, is_going_to_sleep: bool) -> Instant {
            let what = "PrepareForSleep";
            self.logind
                .emit_signal(None::<&str>, LOGIND_PATH, MANAGER, what, &is_going_to_sleep)
                .expect("announce");
            Instant::now()
        }

        /// How long after `announced` it took the lock.
        fn locked_after(&self, announced: Instant) -> Duration {
            let locked = self.locked.recv_timeout(PATIENCE).expect("it locks");
            locked.saturating_duration_since(announced)
        }
    }

    /// Whether the other end of `ours` is let go of within `time`.
    fn is_released(ours: &mut UnixStream, time: Duration) -> bool {
        use std::io::Read;
        ours.set_read_timeout(Some(time)).expect("a timeout");
        matches!(ours.read(&mut [0]), Ok(0))
    }

    /// Nobody else locks, and logind waits for less than usual, or stalls.
    // Mutation check: do not go by what logind says.
    #[test]
    fn the_compositor_locks_in_the_time_that_logind_gives() {
        for (delay_max, within) in [(Some(1_000_000), 1000), (None, 5000)] {
            let Some(guarded) = Guarded::new(&[Does::Grants], delay_max) else {
                return;
            };
            let _held = guarded.inhibited(Does::Grants);
            guarded.has_heard_of_the_delay();
            let took = guarded.locked_after(guarded.announce(true));
            assert!(
                took < Duration::from_millis(within),
                "{delay_max:?}: {took:?}"
            );
        }
    }

    /// Mutation check: go back to the default when it does not answer.
    #[test]
    fn what_logind_said_of_its_delay_holds_until_it_says_something_else() {
        let Some(guarded) = Guarded::new(&[Does::Grants], Some(1_000_000)) else {
            return;
        };
        let _first = guarded.inhibited(Does::Grants);
        guarded.has_heard_of_the_delay();
        guarded.locked_after(guarded.announce(true));
        *guarded.delay_max.lock().expect("the delay") = None;
        guarded.announce(false);
        let _second = guarded.inhibited(Does::Grants);
        guarded.has_heard_of_the_delay();
        let took = guarded.locked_after(guarded.announce(true));
        assert!(took < Duration::from_secs(1), "{took:?}");
    }

    /// Whatever logind does with the request, it is asked again if it refused, the one that
    /// it grants is held until the desktop is hidden, and sleep is heard of meanwhile.
    // Mutation check: do not ask again, or return when there is no answer.
    #[test]
    fn a_logind_that_refuses_or_dawdles_does_not_end_the_guard() {
        let dawdles = Does::Dawdles(Duration::from_millis(2500));
        for does in [Does::Refuses, dawdles, Does::Stalls] {
            let Some(guarded) = Guarded::new(&[does, Does::Grants], Some(5_000_000)) else {
                return;
            };
            let mut held = guarded.inhibited(does);
            if does == Does::Refuses {
                held = guarded.inhibited(Does::Grants);
            }
            if does != Does::Stalls {
                assert!(!is_released(&mut held, Duration::from_secs(3)), "{does:?}");
            }
            let took = guarded.locked_after(guarded.announce(true));
            assert!(took < Duration::from_secs(4), "{does:?}: {took:?}");
            if does != Does::Stalls {
                assert!(is_released(&mut held, PATIENCE), "{does:?}");
            }
            assert!(guarded.inhibited.is_empty(), "{does:?}: one too many");
            guarded.announce(false);
            let mut next = guarded.inhibited(Does::Grants);
            assert!(!is_released(&mut next, Duration::from_millis(300)));
        }
    }

    #[test]
    fn a_sleep_takes_longer_than_logind_waits_and_not_for_ever() {
        for (delay_max, takes) in [(0, 60), (5, 60), (30, 60), (31, 61), (120, 150)] {
            let took = sleep_takes(Duration::from_secs(delay_max));
            assert_eq!(took, Duration::from_secs(takes), "{delay_max}");
        }
        assert_eq!(sleep_takes(Duration::MAX), Duration::from_secs(86_400));
    }

    /// Who unlocks in between comes too late. But it ends, or nobody could unlock any more.
    // Mutation checks: do not say so, or not when logind is gone.
    #[test]
    fn sleep_is_near_until_logind_says_otherwise_or_is_gone() {
        // `InhibitDelayMaxSec=120`: someone else may hold the sleep up as long.
        let Some(guarded) = Guarded::new(&[Does::Grants], Some(120_000_000)) else {
            return;
        };
        let said = || guarded.sleeping.recv_timeout(PATIENCE).expect("it says so");
        let _first = guarded.inhibited(Does::Grants);
        guarded.has_heard_of_the_delay();
        guarded.announce(true);
        assert_eq!(said(), Some(Duration::from_secs(150)));
        guarded.announce(false);
        assert_eq!(said(), None);
        let _second = guarded.inhibited(Does::Grants);
        guarded.announce(true);
        assert!(said().is_some());
        guarded
            .logind
            .wait(guarded.logind.inner().release_name(LOGIND))
            .expect("it goes");
        assert_eq!(said(), None);
    }

    /// One that is granted only while the machine goes to sleep would hold that up, and a
    /// refusal is not followed by another request then.
    // Mutation check: go on waiting for what was asked for, or for the time to ask again.
    #[test]
    fn nothing_is_held_from_the_announcement_to_the_resume() {
        let dawdles = Does::Dawdles(Duration::from_secs(2));
        for does in [dawdles, Does::Refuses] {
            let Some(guarded) = Guarded::new(&[does, Does::Grants], Some(5_000_000)) else {
                return;
            };
            let mut late = guarded.inhibited(does);
            if does == Does::Refuses {
                std::thread::sleep(Duration::from_millis(100));
            }
            guarded.locked_after(guarded.announce(true));
            assert!(is_released(&mut late, Duration::from_secs(4)), "{does:?}");
            let more = guarded.inhibited.recv_timeout(Duration::from_secs(1));
            assert!(more.is_err(), "{does:?}: asked during the suspend");
            guarded.announce(false);
            guarded.inhibited(Does::Grants);
        }
    }

    /// Another user of the bus can make the guard neither let go of what it holds, nor
    /// lock too late, whatever it sends.
    // Mutation check: take anything that refers to a request for its answer.
    #[test]
    fn only_an_answer_is_taken_for_one() {
        for does in [Does::Grants, Does::Stalls] {
            forge_answers(does);
        }
    }

    fn forge_answers(does: Does) {
        let Some(guarded) = Guarded::new(&[does], Some(1_000_000)) else {
            return;
        };
        let mut held = guarded.inhibited(does);
        std::thread::sleep(Duration::from_millis(300));
        let other = icedtea_bus::connect(zbus::connection::Builder::address(
            guarded.bus.address.as_str(),
        ))
        .expect("another user");
        let mut handed = Vec::new();
        for serial in 1..200 {
            for is_signal in [true, false] {
                let builder = if is_signal {
                    Message::signal("/", "org.example.Forged", "Reply")
                } else {
                    let call = Message::method_call("/", "Call").build(&());
                    let call = call.expect("a call");
                    Message::method_return(&call.header())
                };
                let builder = builder
                    .destination(guarded.guard.as_str())
                    .reply_serial(NonZeroU32::new(serial));
                let (ours, theirs) = UnixStream::pair().expect("a pair");
                let inhibitor = OwnedFd::from(StdOwnedFd::from(theirs));
                let forged = builder.build(&inhibitor).expect("a message");
                other.send(&forged).expect("send");
                handed.push(ours);
            }
        }
        // Each is dropped, and what logind gave is not.
        for ours in &mut handed {
            assert!(is_released(ours, Duration::from_secs(2)), "{does:?}");
        }
        assert!(!is_released(&mut held, Duration::from_millis(300)));
        let took = guarded.locked_after(guarded.announce(true));
        assert!(took < Duration::from_secs(1), "{took:?}");
    }

    /// Mutation check: leave out the warning, or take it for an answer.
    #[test]
    fn a_logind_that_is_silent_is_told_of_once() {
        let dawdles = Does::Dawdles(SILENCE * 2 + Duration::from_secs(1));
        let Some(guarded) = Guarded::new(&[dawdles], Some(5_000_000)) else {
            return;
        };
        let mut held = guarded.inhibited(dawdles);
        assert!(!is_released(
            &mut held,
            SILENCE * 2 + Duration::from_secs(2)
        ));
        let log = String::from_utf8(guarded.log.0.lock().expect("the log").clone()).expect("text");
        assert_eq!(log.matches("logind does not answer").count(), 1, "{log}");
        assert!(guarded.inhibited.is_empty(), "asked twice");
        guarded.locked_after(guarded.announce(true));
        assert!(is_released(&mut held, PATIENCE));
    }

    #[test]
    fn a_policy_that_cannot_be_read_does_not_leave_the_desktop_open() {
        assert!(is_wanted(None));
        let locker = |command: Option<&str>, lock_before_sleep| Power {
            locker_command: command.map(str::to_string),
            lock_before_sleep,
            ..Power::default()
        };
        assert!(is_wanted(Some(&locker(Some("swaylock"), true))));
        assert!(!is_wanted(Some(&locker(None, true))));
        // It depends on where this runs whether that has its service of PAM.
        let own = Power::default();
        assert_eq!(is_wanted(Some(&own)), own.can_lock());
        assert!(!is_wanted(Some(&locker(Some("swaylock"), false))));
        let away = Err(RegistryError::Unavailable("away".to_string()));
        assert_eq!(is_locker_damaged(&away), None, "what was known holds");
    }

    /// The machine does not sleep with the desktop on its screens for a setting that is
    /// damaged, whichever it is, and whether that is so from the start or later.
    // Mutation check: have `Policy::load` use defaults, or `learn` keep what was known.
    #[test]
    fn a_damaged_setting_does_not_leave_the_desktop_open() {
        use icedtea_registry_schema::power::{
            LOCK_BEFORE_SLEEP, LOCK_IDLE_TIMEOUT_MS, LOCKER_COMMAND, Policy,
        };
        let set = |command: Option<&str>, lock_before_sleep| Power {
            locker_command: command.map(str::to_string),
            lock_before_sleep,
            ..Power::default()
        };
        let locks = set(Some("lock"), true);
        for (path, stored) in [
            (LOCKER_COMMAND, &locks),
            (LOCKER_COMMAND, &set(None, true)),
            (LOCK_IDLE_TIMEOUT_MS, &locks),
            (LOCK_BEFORE_SLEEP, &locks),
            (LOCK_BEFORE_SLEEP, &set(Some("lock"), false)),
        ] {
            for is_later in [false, true] {
                let schema = icedtea_registry_schema::schema();
                let store = icedtea_registry::Store::in_memory(schema).expect("a store");
                let store = Arc::new(Mutex::new(store));
                let registry = Registry::direct(Arc::clone(&store));
                stored.save(&registry).expect("save");
                let damage = move || {
                    let store = store.lock().expect("the store");
                    store.set_raw(path, &[250, 1]).expect("damage");
                };
                if !is_later {
                    damage();
                    let policy = Policy::load(&registry, None);
                    let is_locker = Some(path == LOCKER_COMMAND);
                    assert_eq!(is_locker_damaged(&policy), is_locker, "{path}");
                }
                // As `follow` does it, which would look again only after a while: nobody
                // says of this store that it has changed.
                let known = Mutex::new(None);
                let follow = |known_before: Option<&Power>| {
                    learn(&known, Policy::load(&registry, known_before));
                };
                follow(None);
                if is_later {
                    let before = known.lock().expect("known").clone();
                    let expected = stored.locker_command.is_some() && stored.lock_before_sleep;
                    assert_eq!(is_wanted(before.as_ref()), expected, "control");
                    damage();
                    follow(before.as_ref());
                }
                let known = known.lock().expect("known");
                assert!(is_wanted(known.as_ref()), "{path}, {is_later}: {known:?}");
            }
        }
    }

    #[test]
    fn an_unlocked_session_sleeps_at_once_if_it_is_not_to_be_locked() {
        let (took, locks) = hidden(false, None);
        assert_eq!(locks, 0);
        assert!(took < own_lock_after(INHIBIT_DELAY_MAX), "{took:?}");
    }
}
