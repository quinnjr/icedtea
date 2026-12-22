//! Power/session policy — the registry home of the old `config.power`.

use std::io;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use icedtea_registry::{KeySpec, Registry, RegistryError, Tag, Value};

use crate::{as_bool, as_opt_str, as_opt_u64, spec, spec_nullable};

pub const LOCKER_COMMAND: &str = "/org/icedtea/power/locker_command";
pub const LOCK_IDLE_TIMEOUT_MS: &str = "/org/icedtea/power/lock_idle_timeout_ms";
pub const LOCK_BEFORE_SLEEP: &str = "/org/icedtea/power/lock_before_sleep";

const ROOT: &str = "/org/icedtea/power";
/// How often to look again for a policy that could not be read, at first and in
/// the end.
const RETRY_MIN: Duration = Duration::from_millis(500);
const RETRY_MAX: Duration = Duration::from_secs(15);
/// How often to look at one that nobody said was changed: a change may come while
/// the subscription is made, or the bus is lost.
const REFRESH: Duration = Duration::from_secs(30);

/// Read the policy with `load` until that works, and again whenever `changed` says
/// so, for the life of the process. `tell` hears of each policy that is new, and of
/// each failure: not to know the policy is not to have none.
fn follow_with(
    load: impl Fn() -> Result<Power, RegistryError>,
    changed: &mpsc::Receiver<()>,
    mut tell: impl FnMut(Result<Power, RegistryError>),
) {
    let mut known = None;
    let mut retry = RETRY_MIN;
    loop {
        let wait = match load() {
            Ok(power) => {
                retry = RETRY_MIN;
                if known.as_ref() != Some(&power) {
                    known = Some(power.clone());
                    tell(Ok(power));
                }
                REFRESH
            }
            Err(err) => {
                tell(Err(err));
                let wait = retry;
                retry = (retry * 2).min(RETRY_MAX);
                wait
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
/// `registry`, or, without one, from [`crate::connect_to_daemon`] once that is there.
pub fn follow(
    registry: Option<Registry>,
    tell: impl FnMut(Result<Power, RegistryError>) + Send + 'static,
) -> io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("icedtea-power-policy".to_string())
        .spawn(move || {
            let given = std::cell::RefCell::new(registry);
            let registry = std::cell::OnceCell::new();
            let (tx, changed) = mpsc::channel();
            let load = || {
                if registry.get().is_none() {
                    let known = given.borrow_mut().take();
                    let opened = known.map_or_else(crate::connect_to_daemon, Ok)?;
                    let tx = tx.clone();
                    let ring = move |_: &[(String, bool)], _| {
                        let _ = tx.send(());
                    };
                    opened.watch(ROOT.to_string(), ring)?;
                    let _ = registry.set(opened);
                }
                registry.get().map_or_else(
                    || Err(RegistryError::Unavailable("not connected".to_string())),
                    Power::load,
                )
            };
            follow_with(load, &changed, tell);
        })
}

pub fn specs() -> Vec<KeySpec> {
    vec![
        spec_nullable(
            LOCKER_COMMAND,
            Tag::Str,
            "Shell command that secures the screen, or null when no locker is configured.",
        ),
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
            locker_command: None,
            lock_idle_timeout_ms: None,
            lock_before_sleep: true,
        }
    }
}

impl Power {
    pub fn load(reg: &Registry) -> Result<Power, RegistryError> {
        let (locker_command, _) = reg.get(LOCKER_COMMAND)?;
        let (lock_idle_timeout_ms, _) = reg.get(LOCK_IDLE_TIMEOUT_MS)?;
        let (lock_before_sleep, _) = reg.get(LOCK_BEFORE_SLEEP)?;
        Ok(Power {
            locker_command: as_opt_str(locker_command, LOCKER_COMMAND)?,
            lock_idle_timeout_ms: as_opt_u64(lock_idle_timeout_ms, LOCK_IDLE_TIMEOUT_MS)?,
            lock_before_sleep: as_bool(lock_before_sleep, LOCK_BEFORE_SLEEP)?,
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

    pub fn save(&self, reg: &Registry) -> Result<u64, RegistryError> {
        reg.set_many(&self.entries())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;

    use super::*;

    fn with_locker(command: &str) -> Power {
        Power {
            locker_command: Some(command.to_string()),
            ..Power::default()
        }
    }

    /// Follow what `loads` has in store, and return what is told until it runs out.
    fn told(loads: Vec<Result<Power, RegistryError>>) -> Vec<Option<String>> {
        let loads = RefCell::new(VecDeque::from(loads));
        let (tx, changed) = mpsc::channel();
        let told = RefCell::new(Vec::new());
        let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let load = || {
                let _ = tx.send(());
                let next = loads.borrow_mut().pop_front();
                next.unwrap_or_else(|| std::panic::resume_unwind(Box::new("done")))
            };
            follow_with(load, &changed, |power| {
                let command = power.map(|power| power.locker_command.unwrap_or_default());
                told.borrow_mut().push(command.ok());
            });
        }));
        assert!(ended.is_err());
        told.into_inner()
    }

    fn unavailable() -> Result<Power, RegistryError> {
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
            Ok(Power::default()),
        ];
        let expected = [None, Some("a"), None, Some("b"), Some("")];
        let expected: Vec<_> = expected.map(|c| c.map(str::to_string)).into();
        assert_eq!(told(loads), expected);
    }
}
