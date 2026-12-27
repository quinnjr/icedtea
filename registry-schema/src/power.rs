//! Power/session policy — the registry home of the old `config.power`.

use std::io;
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use icedtea_registry::{KeySpec, Registry, RegistryError, Tag, Value};

pub use icedtea_registry::bus::{BACKOFF_MAX, BACKOFF_MIN, backoff};

use crate::{as_bool, as_opt_str, as_opt_u64, fixed, spec, spec_nullable};

pub const LOCKER_COMMAND: &str = "/org/icedtea/power/locker_command";
pub const LOCK_IDLE_TIMEOUT_MS: &str = "/org/icedtea/power/lock_idle_timeout_ms";
pub const LOCK_BEFORE_SLEEP: &str = "/org/icedtea/power/lock_before_sleep";

const ROOT: &str = "/org/icedtea/power";

/// The program that is the desktop's own lock screen, and the name of its service of PAM.
pub const OWN_LOCKER: &str = "icedtea-locker";
/// Its status when it has not locked, as PAM could not say yes to anyone. Another try would end the
/// same.
pub const CANNOT_UNLOCK: u8 = 3;
/// That of its `--check` when PAM has not answered in time, so that nothing is known.
pub const NO_ANSWER: u8 = 4;
/// Where PAM has the services of programs: those that the administrator has written, and those of
/// the packages.
pub const PAM_DIRECTORIES: [&str; 2] = ["/etc/pam.d", "/usr/lib/pam.d"];

/// How often to look again for a policy that could not be read, at first and in
/// the end.
const RETRY_MIN: Duration = Duration::from_millis(500);
const RETRY_MAX: Duration = Duration::from_secs(15);
/// How often to look at one that nobody said was changed: a change may come while
/// the subscription is made, or the bus is lost.
const REFRESH: Duration = Duration::from_secs(30);

/// When to lock an idle session if the setting is damaged.
pub const IDLE_IF_DAMAGED_MS: u64 = 10 * 60 * 1000;

/// How long logind waits for a `delay` inhibitor (`InhibitDelayMaxSec`), if it does not
/// say. Then it sleeps all the same.
pub const INHIBIT_DELAY_MAX: Duration = Duration::from_secs(5);
/// How much sooner than that an inhibitor counts as of no use any more: logind began to
/// count before we heard of the sleep.
pub const INHIBIT_MARGIN: Duration = Duration::from_millis(500);

/// How long after a sleep was announced an inhibitor surely still holds it up, if logind
/// waits for `delay_max`.
#[must_use]
pub fn inhibitor_holds_for(delay_max: Duration) -> Duration {
    delay_max.saturating_sub(INHIBIT_MARGIN)
}

/// How long after that, at most, the compositor locks by itself.
const OWN_LOCK_AFTER: Duration = Duration::from_millis(1500);

/// How long after a sleep was announced the compositor locks if nobody else has, if logind
/// waits for `delay_max`. The rest is to get its own lock on the screen.
#[must_use]
pub fn own_lock_after(delay_max: Duration) -> Duration {
    OWN_LOCK_AFTER.min(inhibitor_holds_for(delay_max) / 3)
}

/// What to lock by. Unlike [`Power`], which is what Settings shows, it never takes
/// a setting that is there but cannot be read for one that says not to lock.
#[derive(Debug, Clone, PartialEq)]
pub struct Policy {
    pub power: Power,
    /// The settings that are damaged, for which `power` has what they were before if
    /// that locks, or else what does.
    pub damaged: Vec<&'static str>,
}

impl Policy {
    /// Read it, given what was `known` before.
    ///
    /// # Errors
    ///
    /// When the registry cannot be read, or when what is damaged is the locker and
    /// none is known: nothing can stand in for that one.
    pub fn load(reg: &Registry, known: Option<&Power>) -> Result<Policy, RegistryError> {
        let mut damaged = Vec::new();
        let locker_command = match strict(reg, LOCKER_COMMAND, as_opt_str) {
            Err(err) if is_damage(&err) => {
                damaged.push(LOCKER_COMMAND);
                match known.and_then(|power| power.locker_command.clone()) {
                    Some(command) => Some(command),
                    None => return Err(err),
                }
            }
            read => read?,
        };
        let lock_idle_timeout_ms = match strict(reg, LOCK_IDLE_TIMEOUT_MS, as_opt_u64) {
            Err(err) if is_damage(&err) => {
                damaged.push(LOCK_IDLE_TIMEOUT_MS);
                let before = known.and_then(|power| power.lock_idle_timeout_ms);
                before.or(Some(IDLE_IF_DAMAGED_MS))
            }
            read => read?,
        };
        let lock_before_sleep = match strict(reg, LOCK_BEFORE_SLEEP, as_bool) {
            Err(err) if is_damage(&err) => {
                damaged.push(LOCK_BEFORE_SLEEP);
                true
            }
            read => read?,
        };
        Ok(Policy {
            power: Power {
                locker_command,
                lock_idle_timeout_ms,
                lock_before_sleep,
            },
            damaged,
        })
    }
}

/// Whether a setting is there but cannot be read, and not the registry: trying again
/// does not help.
pub fn is_damage(err: &RegistryError) -> bool {
    use RegistryError::{Corrupt, TypeMismatch};
    matches!(err, Corrupt { .. } | TypeMismatch { .. })
}

/// The key `path`. Its default is only for one that the daemon does not know, as it
/// still runs from before there was such a key.
fn strict<T>(
    reg: &Registry,
    path: &str,
    parse: impl Fn(Value, &str) -> Result<T, RegistryError>,
) -> Result<T, RegistryError> {
    let value = match reg.get(path) {
        Ok((value, _)) => value,
        Err(err @ RegistryError::NotFound(_)) => {
            let mut specs = specs().into_iter();
            specs.find(|spec| spec.path == path).ok_or(err)?.default
        }
        Err(err) => return Err(err),
    };
    parse(value, path)
}

/// How long to wait before the next look at a policy that could not be read for so long. A
/// lock may wait for it, and comes little later than it could have.
fn retry_after(unread_for: Duration) -> Duration {
    (unread_for / 4).clamp(RETRY_MIN, RETRY_MAX)
}

/// Read the policy with `load`, which is given the one before, until that works, and
/// again whenever `changed` says so, for the life of the process. `tell` hears of each
/// policy that is new, and of each failure: not to know the policy is not to have none.
fn follow_with(
    load: impl Fn(Option<&Power>) -> Result<Policy, RegistryError>,
    changed: &mpsc::Receiver<()>,
    mut tell: impl FnMut(Result<Policy, RegistryError>),
) {
    let mut known: Option<Policy> = None;
    // After a good look, from the next one on at the earliest.
    let mut unread_since = Instant::now();
    loop {
        let wait = match load(known.as_ref().map(|known| &known.power)) {
            Ok(policy) => {
                if known.as_ref() != Some(&policy) {
                    known = Some(policy.clone());
                    tell(Ok(policy));
                }
                unread_since = Instant::now() + REFRESH;
                REFRESH
            }
            Err(err) => {
                // Known to be none before, which it no longer is.
                if is_damage(&err) {
                    known = None;
                }
                tell(Err(err));
                retry_after(unread_since.elapsed())
            }
        };
        match changed.recv_timeout(wait) {
            Ok(()) | Err(RecvTimeoutError::Timeout) => {}
            // A store that is not shared tells of no change.
            Err(RecvTimeoutError::Disconnected) => std::thread::sleep(wait.min(RETRY_MIN)),
        }
    }
}

/// Keep `tell` up to date with the policy, on a thread of its own. It is read from
/// `registry`, or, without one, from what `connect` returns once that is there.
///
/// After an error the last one that was told still holds, unless [`is_damage`] says
/// that the locker is damaged. Then it is not known whether there is one.
pub fn follow(
    registry: Option<Registry>,
    connect: fn() -> Result<Registry, RegistryError>,
    tell: impl FnMut(Result<Policy, RegistryError>) + Send + 'static,
) -> io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("icedtea-power-policy".to_string())
        .spawn(move || {
            let given = std::cell::RefCell::new(registry);
            let registry = std::cell::OnceCell::new();
            let (tx, changed) = mpsc::channel();
            let load = |known: Option<&Power>| {
                if registry.get().is_none() {
                    let given = given.borrow_mut().take();
                    let opened = given.map_or_else(connect, Ok)?;
                    let tx = tx.clone();
                    let ring = move |_: &[(String, bool)], _| {
                        let _ = tx.send(());
                    };
                    opened.watch(ROOT.to_string(), ring)?;
                    let _ = registry.set(opened);
                }
                registry.get().map_or_else(
                    || Err(RegistryError::Unavailable("not connected".to_string())),
                    |registry| Policy::load(registry, known),
                )
            };
            follow_with(load, &changed, tell);
        })
}

pub fn specs() -> Vec<KeySpec> {
    vec![
        KeySpec {
            nullable: true,
            ..spec(
                LOCKER_COMMAND,
                Tag::Str,
                Value::Str(OWN_LOCKER.to_string()),
                "Shell command that locks the screen, or null for none. icedtea-locker needs its file in /etc/pam.d.",
            )
        },
        spec_nullable(
            LOCK_IDLE_TIMEOUT_MS,
            Tag::Uint,
            "Lock after this many milliseconds of seat idle, or null to disable idle-lock.",
        ),
        spec(
            LOCK_BEFORE_SLEEP,
            Tag::Bool,
            Value::Bool(true),
            "Attempt to lock before suspend/hibernate (a no-op without a locker command).",
        ),
    ]
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Power {
    pub locker_command: Option<String>,
    pub lock_idle_timeout_ms: Option<u64>,
    pub lock_before_sleep: bool,
}

impl Default for Power {
    fn default() -> Self {
        Power {
            locker_command: Some(OWN_LOCKER.to_string()),
            lock_idle_timeout_ms: None,
            lock_before_sleep: true,
        }
    }
}

/// The program that this `locker_command` starts, if that is the desktop's own.
pub fn own_locker(command: &str) -> Option<&str> {
    let program = command.split_whitespace().next()?;
    let is_own = Path::new(program)
        .file_name()
        .is_some_and(|it| it == OWN_LOCKER);
    is_own.then_some(program)
}

impl Power {
    /// The program of the locker, if that is the desktop's own.
    pub fn own_locker(&self) -> Option<&str> {
        own_locker(self.locker_command.as_deref()?)
    }

    /// Whether there is a locker that an open session may be locked with. The desktop's own is none
    /// without its service of PAM, as it could not unlock then. Of any other nothing is known.
    ///
    /// One that is locked has to have its lock screen, whatever this says.
    pub fn can_lock(&self) -> bool {
        self.can_lock_with(&PAM_DIRECTORIES)
    }

    /// As [`Self::can_lock`], with the services in these `directories`.
    pub fn can_lock_with(&self, directories: &[impl AsRef<Path>]) -> bool {
        // One that cannot be looked at is there.
        let is_there = |directory: &Path| directory.join(OWN_LOCKER).try_exists().unwrap_or(true);
        self.locker_command.is_some()
            && (self.own_locker().is_none()
                || directories
                    .iter()
                    .any(|directory| is_there(directory.as_ref())))
    }

    /// As the settings app shows it. Whoever locks goes by a [`Policy`].
    pub fn load(reg: &Registry) -> Result<Power, RegistryError> {
        Ok(Power {
            locker_command: fixed(reg, LOCKER_COMMAND, as_opt_str)?,
            lock_idle_timeout_ms: fixed(reg, LOCK_IDLE_TIMEOUT_MS, as_opt_u64)?,
            lock_before_sleep: fixed(reg, LOCK_BEFORE_SLEEP, as_bool)?,
        })
    }

    pub fn entries(&self) -> Vec<(String, Value)> {
        vec![
            (
                LOCKER_COMMAND.to_string(),
                match &self.locker_command {
                    Some(cmd) => Value::Str(cmd.clone()),
                    None => Value::Null,
                },
            ),
            (
                LOCK_IDLE_TIMEOUT_MS.to_string(),
                match self.lock_idle_timeout_ms {
                    Some(ms) => Value::Uint(ms),
                    None => Value::Null,
                },
            ),
            (
                LOCK_BEFORE_SLEEP.to_string(),
                Value::Bool(self.lock_before_sleep),
            ),
        ]
    }

    pub fn save(&self, reg: &Registry) -> Result<Vec<String>, RegistryError> {
        crate::write(reg, &[], self.entries())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;

    use super::*;

    /// An own locker that nobody could unlock is none.
    // Mutation checks: look at nothing, or for any locker; take any word for the program.
    #[test]
    fn only_our_own_locker_needs_its_service() {
        let with = tempfile::tempdir().expect("a directory");
        let without = tempfile::tempdir().expect("a directory");
        std::fs::write(with.path().join(OWN_LOCKER), "").expect("write");
        let power = |command: Option<&str>| Power {
            locker_command: command.map(str::to_string),
            ..Power::default()
        };
        for (command, own) in [
            (Some("icedtea-locker"), Some("icedtea-locker")),
            (Some(" /opt/icedtea-locker -x"), Some("/opt/icedtea-locker")),
            (Some("swaylock -f"), None),
            (Some("sleep 1; icedtea-locker"), None),
            (Some("/icedtea-locker/mine"), None),
            (Some(""), None),
        ] {
            let power = power(command);
            assert_eq!(power.own_locker(), own);
            assert!(power.can_lock_with(&[without.path(), with.path()]));
            assert_eq!(power.can_lock_with(&[without.path()]), own.is_none());
        }
        assert!(!power(None).can_lock_with(&[with.path()]));
        assert!(Power::default().own_locker().is_some());
        assert!(!Power::default().can_lock_with(&[] as &[&str]));
    }

    /// Half of what logind waits, at least, is left to get the lock on the screen.
    // Mutation check: leave out the third, or the most that it is.
    #[test]
    fn the_compositor_locks_well_before_logind_goes_on() {
        let ms = Duration::from_millis;
        for (delay_max, after) in [
            (Duration::ZERO, Duration::ZERO),
            (ms(500), Duration::ZERO),
            (ms(2000), ms(500)),
            (INHIBIT_DELAY_MAX, OWN_LOCK_AFTER),
            (Duration::from_secs(60), OWN_LOCK_AFTER),
        ] {
            assert_eq!(own_lock_after(delay_max), after, "{delay_max:?}");
        }
        assert!(own_lock_after(ms(1000)) < ms(200));
    }

    /// A quarter of the time at most is lost.
    // Mutation check: wait twice as long each time.
    #[test]
    fn a_policy_that_can_be_read_again_is_soon_known() {
        let sec = Duration::from_secs;
        for (unread_for, after) in [
            (Duration::ZERO, RETRY_MIN),
            (sec(1), RETRY_MIN),
            (sec(12), sec(3)),
            (sec(3600), RETRY_MAX),
        ] {
            assert_eq!(retry_after(unread_for), after, "{unread_for:?}");
        }
    }

    fn with_locker(command: &str) -> Policy {
        Policy {
            power: Power {
                locker_command: Some(command.to_string()),
                ..Power::default()
            },
            damaged: Vec::new(),
        }
    }

    /// Follow what `loads` has in store, and return what is told until it runs out.
    fn told(loads: Vec<Result<Policy, RegistryError>>) -> Vec<Option<String>> {
        let loads = RefCell::new(VecDeque::from(loads));
        let (tx, changed) = mpsc::channel();
        let told = RefCell::new(Vec::new());
        let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let load = |_: Option<&Power>| {
                let _ = tx.send(());
                let next = loads.borrow_mut().pop_front();
                next.unwrap_or_else(|| std::panic::resume_unwind(Box::new("done")))
            };
            follow_with(load, &changed, |power| {
                let command = power.map(|policy| policy.power.locker_command.unwrap_or_default());
                told.borrow_mut().push(command.ok());
            });
        }));
        assert!(ended.is_err());
        told.into_inner()
    }

    fn unavailable() -> Result<Policy, RegistryError> {
        Err(RegistryError::Unavailable("down".to_string()))
    }

    #[test]
    fn a_policy_is_read_until_it_is_known_and_then_followed() {
        let loads = vec![
            unavailable(),
            Ok(with_locker("a")),
            Ok(with_locker("a")),
            unavailable(),
            Ok(with_locker("b")),
            Ok(Policy {
                power: Power {
                    locker_command: None,
                    ..Power::default()
                },
                damaged: Vec::new(),
            }),
        ];
        let expected = [None, Some("a"), None, Some("b"), Some("")];
        let expected: Vec<_> = expected.map(|c| c.map(str::to_string)).into();
        assert_eq!(told(loads), expected);
    }

    /// A registry with this policy, where the keys `damaged` hold `bytes`.
    fn damaged_registry(power: &Power, damaged: &[&str], bytes: &[u8]) -> Registry {
        let store = icedtea_registry::Store::in_memory(crate::schema()).unwrap();
        store.set_many(&power.entries()).unwrap();
        for path in damaged {
            store.set_raw(path, bytes).unwrap();
        }
        Registry::direct(std::sync::Arc::new(std::sync::Mutex::new(store)))
    }

    /// A record, which decodes but is not for any of these keys.
    fn wrong_type() -> Vec<u8> {
        let mut bytes = Vec::new();
        Value::Record(Default::default()).encode(&mut bytes);
        bytes
    }

    /// Whoever locks is never told "no locker", "not when idle" or "not before sleep"
    /// by a setting that is damaged, while Settings has the rest all the same.
    // Mutation check: read any of the three with `fixed`.
    #[test]
    fn a_damaged_setting_never_says_not_to_lock() {
        let off = Power {
            locker_command: None,
            lock_idle_timeout_ms: None,
            lock_before_sleep: false,
        };
        let on = Power {
            locker_command: Some("lock".to_string()),
            lock_idle_timeout_ms: Some(9),
            lock_before_sleep: true,
        };
        for bytes in [vec![250, 1], wrong_type()] {
            for stored in [&on, &off] {
                let reg = damaged_registry(stored, &[LOCKER_COMMAND], &bytes);
                for known in [None, Some(&off)] {
                    let err = Policy::load(&reg, known).expect_err("no locker is known");
                    assert!(is_damage(&err), "{err}");
                }
                let kept = Policy::load(&reg, Some(&on)).unwrap();
                assert_eq!(kept.power.locker_command.as_deref(), Some("lock"));
                assert_eq!(kept.damaged, [LOCKER_COMMAND]);
                let shown = Power::load(&reg).unwrap().locker_command;
                assert_eq!(shown, Power::default().locker_command);

                let reg = damaged_registry(stored, &[LOCK_IDLE_TIMEOUT_MS], &bytes);
                for (known, expected) in [
                    (None, IDLE_IF_DAMAGED_MS),
                    (Some(&off), IDLE_IF_DAMAGED_MS),
                    (Some(&on), 9),
                ] {
                    let policy = Policy::load(&reg, known).unwrap();
                    assert_eq!(policy.power.lock_idle_timeout_ms, Some(expected));
                    assert_eq!(policy.power.locker_command, stored.locker_command);
                    assert_eq!(policy.damaged, [LOCK_IDLE_TIMEOUT_MS]);
                }
                assert_eq!(Power::load(&reg).unwrap().lock_idle_timeout_ms, None);

                let reg = damaged_registry(stored, &[LOCK_BEFORE_SLEEP], &bytes);
                for known in [None, Some(&off), Some(&on)] {
                    let policy = Policy::load(&reg, known).unwrap();
                    assert!(policy.power.lock_before_sleep);
                    assert_eq!(policy.power.locker_command, stored.locker_command);
                    assert_eq!(policy.damaged, [LOCK_BEFORE_SLEEP]);
                }
            }
        }
    }

    /// What says so itself still does, and so does a daemon that has no such key.
    #[test]
    fn a_policy_that_can_be_read_is_what_is_set() {
        let off = Power {
            locker_command: None,
            lock_idle_timeout_ms: None,
            lock_before_sleep: false,
        };
        let policy = Policy::load(&damaged_registry(&off, &[], &[]), None).unwrap();
        assert_eq!((policy.power, policy.damaged), (off, Vec::new()));

        let empty = icedtea_registry::Schema::new(Vec::new()).unwrap();
        let store = icedtea_registry::Store::in_memory(empty).unwrap();
        let reg = Registry::direct(std::sync::Arc::new(std::sync::Mutex::new(store)));
        let policy = Policy::load(&reg, None).unwrap();
        assert_eq!(
            (policy.power, policy.damaged),
            (Power::default(), Vec::new())
        );
        let gone = Registry::direct_failing(
            std::sync::Arc::new(std::sync::Mutex::new(
                icedtea_registry::Store::in_memory(crate::schema()).unwrap(),
            )),
            |call, path| call == "get" && path == LOCK_IDLE_TIMEOUT_MS,
        );
        let err = Policy::load(&gone, None).expect_err("it does not answer");
        assert!(!is_damage(&err), "{err}");
    }
}
