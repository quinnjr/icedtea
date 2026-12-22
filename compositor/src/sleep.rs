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

use std::os::fd::OwnedFd as StdOwnedFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;
use icedtea_registry::{Registry, RegistryError};
use icedtea_registry_schema::Power;
use icedtea_registry_schema::power::{Policy, is_damage};
use zbus::blocking::{Connection, MessageIterator, fdo::DBusProxy};
use zbus::{MatchRule, zvariant::OwnedFd};

use crate::dbus::DbCommand;

const LOGIND: &str = "org.freedesktop.login1";
const LOGIND_PATH: &str = "/org/freedesktop/login1";
const MANAGER: &str = "org.freedesktop.login1.Manager";
/// How long the session daemon gets to have the session locked.
const OWN_LOCK_AFTER: Duration = Duration::from_millis(1500);
/// How long to hold sleep. logind lets go after 5 s by itself.
const HOLD: Duration = Duration::from_secs(4);
const POLL: Duration = Duration::from_millis(50);
/// How long the loop gets to answer.
const ANSWER: Duration = Duration::from_millis(500);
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

    fn send(&self, command: DbCommand) {
        let _ = self.commands.send(command);
        crate::backend::wake(&self.wake);
    }

    fn ask<T>(&self, command: impl FnOnce(Sender<T>) -> DbCommand) -> Option<T> {
        let (reply, answer) = crossbeam_channel::bounded(1);
        self.send(command(reply));
        answer.recv_timeout(ANSWER).ok()
    }
}

/// Hold sleep from here on, for the compositor at `socket`. `has_config` is
/// whether the settings were read at the start; if not, have them read once the
/// registry is there.
pub(crate) fn guard(ask: Loop, socket: &str, registry: Option<Registry>, has_config: bool) {
    let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR") else {
        return;
    };
    let socket = Path::new(&runtime_dir).join(socket);
    let policy = Arc::new(Mutex::new(None::<Power>));
    let known = Arc::clone(&policy);
    let mut has_config = has_config;
    let reload = ask.commands.clone();
    let wake = ask.wake.try_clone();
    let followed = icedtea_registry_schema::power::follow(registry, move |policy| {
        if let Some(is_damaged) = is_locker_damaged(&policy) {
            let _ = reload.send(DbCommand::LockerDamaged(is_damaged));
            if let Ok(wake) = &wake {
                crate::backend::wake(wake);
            }
        }
        if learn(&known, policy) && !std::mem::replace(&mut has_config, true) {
            let _ = reload.send(DbCommand::ReloadConfig);
            if let Ok(wake) = &wake {
                crate::backend::wake(wake);
            }
        }
    });
    if let Err(err) = followed {
        tracing::error!(%err, "cannot follow whether to lock before sleep");
    }
    let guarding = std::thread::Builder::new()
        .name("icedtea-sleep".to_string())
        .spawn(move || {
            let mut said = String::new();
            loop {
                if let Err(err) = hold_sleep(&ask, &socket, &policy) {
                    // There may be no system bus at all, which is said once.
                    let err = err.to_string();
                    if err != said {
                        tracing::warn!(%err, "cannot hold sleep until the desktop is hidden; trying again");
                        said = err;
                    }
                }
                std::thread::sleep(RECONNECT);
            }
        });
    if let Err(err) = guarding {
        tracing::error!(%err, "sleep will not wait for this compositor");
    }
}

fn inhibit(system: &Connection) -> zbus::Result<StdOwnedFd> {
    let what = (
        "sleep",
        "icedtea-compositor",
        "Hide the desktop before sleep",
        "delay",
    );
    let reply = system.call_method(Some(LOGIND), LOGIND_PATH, Some(MANAGER), "Inhibit", &what)?;
    let held: OwnedFd = reply.body().deserialize()?;
    Ok(held.into())
}

/// Hold it for as long as the system bus is there.
fn hold_sleep(ask: &Loop, socket: &Path, policy: &Mutex<Option<Power>>) -> zbus::Result<()> {
    let system = Connection::system()?;
    let bus = DBusProxy::new(&system)?;
    bus.add_match_rule(
        MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(LOGIND)?
            .interface(MANAGER)?
            .member("PrepareForSleep")?
            .build(),
    )?;
    // Whoever restarts logind has it forget who holds it.
    bus.add_match_rule(
        MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender("org.freedesktop.DBus")?
            .interface("org.freedesktop.DBus")?
            .member("NameOwnerChanged")?
            .arg(0, LOGIND)?
            .build(),
    )?;
    let messages = MessageIterator::from(&system);
    let take = || {
        inhibit(&system)
            .inspect_err(
                |err| tracing::error!(%err, "cannot hold sleep until the desktop is hidden"),
            )
            .ok()
    };
    let mut held = take();
    // Anyone may send anything to us, but not in the name of logind.
    let mut logind = bus
        .get_name_owner(LOGIND.try_into()?)
        .ok()
        .map(|owner| owner.to_string());
    for message in messages {
        let message = message?;
        let header = message.header();
        if header.message_type() != zbus::message::Type::Signal {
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
                        hide_desktop(ask, wanted, || crate::lock::take(socket));
                        drop(held.take());
                    }
                    Ok(false) => held = take(),
                    Err(err) => tracing::warn!(%err, "logind said something else"),
                }
            }
            Some("NameOwnerChanged") if sender == Some("org.freedesktop.DBus") => {
                let owner = message.body().deserialize::<(String, String, String)>();
                if let Ok((name, _, new)) = owner
                    && name == LOGIND
                {
                    if !new.is_empty() {
                        held = take();
                    }
                    logind = Some(new);
                }
            }
            _ => {}
        }
    }
    Err(zbus::Error::Failure("the system bus is gone".to_string()))
}

/// Take in what was read of the policy, and return whether the registry answered.
fn learn(known: &Mutex<Option<Power>>, policy: Result<Policy, RegistryError>) -> bool {
    let mut known = known.lock().unwrap_or_else(PoisonError::into_inner);
    match policy {
        Ok(Policy { power, damaged }) => {
            if !damaged.is_empty() {
                tracing::warn!(?damaged, "damaged lock settings; locking all the same");
            }
            *known = Some(power);
            true
        }
        // There may be a locker, so it does not count as there being none.
        Err(err) if is_damage(&err) => {
            tracing::warn!(%err, "cannot read which locker there is");
            *known = None;
            true
        }
        // What was known before still holds.
        Err(err) => {
            tracing::warn!(%err, "cannot read whether to lock before sleep");
            false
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

/// Whether to lock before sleep by this policy, `None` if it is not known.
fn is_wanted(policy: Option<&Power>) -> bool {
    policy.is_none_or(|power| power.lock_before_sleep && power.locker_command.is_some())
}

/// Return once the desktop is off every screen, or there is no point in waiting
/// for it. `lock` is for if nobody else does it, and `wanted` whether to, which may
/// become known meanwhile.
fn hide_desktop(ask: &Loop, wanted: impl Fn() -> bool, lock: impl Fn() -> std::io::Result<()>) {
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
            if !tried && announced.elapsed() >= OWN_LOCK_AFTER {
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
        assert!(took >= OWN_LOCK_AFTER && took < HOLD, "{took:?}");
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
        assert!(took < OWN_LOCK_AFTER, "{took:?}");
    }
}
