//! Tell the user, on their screen, that locking does not work.
//!
//! The journal is no place for that: whoever walks away from a machine that they
//! believe to be locked does not read it.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

use zbus::blocking::connection::Builder;
use zbus::zvariant::Value;

/// Why the session is not locked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trouble {
    /// There is no `locker_command`.
    NoLocker,
    /// The settings that would name it cannot be read.
    NoPolicy,
    /// The setting that would name it is damaged.
    LockerDamaged,
    /// It is damaged, but was read before.
    LockerRemembered,
    /// Another setting of when to lock is damaged, and what locks stands in for it.
    PolicyDamaged,
    /// The locker does not lock.
    NotLocking,
    /// The machine slept, and was not locked in time.
    SleptUnlocked,
    /// Another program has the name that `icedtea-session lock` calls.
    NameTaken,
}

impl Trouble {
    /// Whether it is about the policy, and so over when nothing is wrong with that.
    fn is_with_policy(self) -> bool {
        match self {
            Self::NoLocker
            | Self::NoPolicy
            | Self::LockerDamaged
            | Self::LockerRemembered
            | Self::PolicyDamaged => true,
            Self::NotLocking | Self::SleptUnlocked | Self::NameTaken => false,
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::NameTaken => "Locking may not work",
            Self::LockerRemembered | Self::PolicyDamaged => "A lock setting is damaged",
            _ => "This computer is not locked",
        }
    }

    fn text(self) -> &'static str {
        match self {
            Self::NoLocker => {
                "No lock screen is set up. Set a lock command in the power settings to lock this computer."
            }
            Self::NoPolicy => {
                "The settings cannot be read, so it is not known how to lock this computer. It is locked as soon as they can be."
            }
            Self::LockerDamaged => {
                "The lock command that is set is damaged, so it is not known how to lock this computer. Running “registry unset /org/icedtea/power/locker_command” clears it, so that it can be set again."
            }
            Self::LockerRemembered => {
                "The lock command that is set is damaged. The one from before still locks this computer, but not after the next login. Running “registry unset /org/icedtea/power/locker_command” clears it, so that it can be set again."
            }
            Self::PolicyDamaged => {
                "When to lock this computer cannot be read in full. What cannot be is taken for yes: it is locked before sleep, or when idle for as long as was set before, or else ten minutes. Running “registry reset /org/icedtea/power” clears the lock settings, the lock command too."
            }
            Self::NotLocking => {
                "The lock screen was started several times and did not lock this computer. Check the lock command in the power settings."
            }
            Self::SleptUnlocked => {
                "The computer went to sleep before its screen was locked. Anyone who woke it up could use it."
            }
            Self::NameTaken => {
                "Another program answers in place of the one that locks this computer, so locking it by a key or a menu may do nothing. It is still locked when idle and before sleep, if that is set."
            }
        }
    }
}

/// Whoever tells the user: `None` is that nothing is wrong with the policy any more.
pub type Tell = dyn Fn(Option<Trouble>) + Send + Sync;

/// How long to wait for a notification daemon that was not there.
const RETRY: Duration = Duration::from_secs(5);

/// How long the notification daemon has for an answer.
const ANSWER: Duration = Duration::from_secs(5);

/// One that shows a notification. It does not wait for that: the notification
/// daemon may hang, or not be there yet.
pub fn notifier() -> std::io::Result<Box<Tell>> {
    let (troubles, received) = std::sync::mpsc::channel::<Option<Trouble>>();
    std::thread::Builder::new()
        .name("icedtea-session-notice".to_string())
        .spawn(move || deliver(&received, RETRY, show))?;
    let troubles = std::sync::Mutex::<Sender<Option<Trouble>>>::new(troubles);
    Ok(Box::new(move |trouble| {
        let troubles = troubles.lock().unwrap_or_else(|e| e.into_inner());
        let _ = troubles.send(trouble);
    }))
}

/// Show each trouble, and the last one again until that succeeds. `show` is told
/// which notification to replace, and returns the new one. For `None` it is to take
/// that one away.
fn deliver(
    received: &Receiver<Option<Trouble>>,
    retry: Duration,
    mut show: impl FnMut(Option<Trouble>, u32) -> zbus::Result<u32>,
) {
    let mut last = 0;
    let mut shown = None::<Trouble>;
    let mut undelivered = None::<Option<Trouble>>;
    loop {
        let next = match undelivered {
            Some(_) => received.recv_timeout(retry),
            None => received.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        let (trouble, is_new) = match (next, undelivered) {
            (Ok(Some(trouble)), _) => (Some(trouble), true),
            // It takes the place of what is shown.
            (Ok(None), Some(Some(other))) if !other.is_with_policy() => continue,
            (Ok(None), _) => {
                undelivered = None;
                if !shown.is_some_and(Trouble::is_with_policy) {
                    continue;
                }
                (None, true)
            }
            (Err(RecvTimeoutError::Timeout), Some(trouble)) => (trouble, false),
            _ => return,
        };
        undelivered = match show(trouble, last) {
            Ok(id) => {
                last = id;
                shown = trouble;
                None
            }
            Err(err) => {
                if is_new {
                    tracing::error!(%err, ?trouble, "cannot tell the user; trying again");
                }
                Some(trouble)
            }
        };
    }
}

/// Replaces the one before. It stays until it is dismissed, or there is no trouble.
///
/// Only a daemon that answers is told of it. One that hangs would get it with each
/// try, and show them all if it ever went on.
fn show(trouble: Option<Trouble>, replaces: u32) -> zbus::Result<u32> {
    let name = "org.freedesktop.Notifications";
    let path = "/org/freedesktop/Notifications";
    let bus = Builder::session()?.method_timeout(ANSWER).build()?;
    match bus.call_method(Some(name), path, Some(name), "GetServerInformation", &()) {
        // That it does not know the question is an answer.
        Ok(_) | Err(zbus::Error::MethodError(..)) => {}
        Err(err) => return Err(err),
    }
    let Some(trouble) = trouble else {
        return match bus.call_method(Some(name), path, Some(name), "CloseNotification", &replaces) {
            // It was dismissed.
            Ok(_) | Err(zbus::Error::MethodError(..)) => Ok(0),
            Err(err) => Err(err),
        };
    };
    let critical = HashMap::from([("urgency", Value::U8(2))]);
    let actions: [&str; 0] = [];
    let content = (
        "icedtea",
        replaces,
        "dialog-warning",
        trouble.title(),
        trouble.text(),
        &actions[..],
        critical,
        0_i32,
    );
    bus.call_method(Some(name), path, Some(name), "Notify", &content)?
        .body()
        .deserialize()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As at a login, where the notification daemon starts as well.
    #[test]
    fn what_could_not_be_shown_is_shown_once_that_works() {
        let (troubles, received) = std::sync::mpsc::channel();
        let (shown, show) = std::sync::mpsc::channel();
        let mut calls = 0;
        std::thread::spawn(move || {
            deliver(&received, Duration::from_millis(20), |trouble, replaces| {
                calls += 1;
                let _ = shown.send((calls, trouble, replaces));
                match calls {
                    1..=3 => Err(zbus::Error::Failure("nobody is there".to_string())),
                    _ => Ok(7),
                }
            });
        });
        troubles.send(Some(Trouble::NoPolicy)).expect("send");
        let next = || show.recv_timeout(Duration::from_secs(5)).expect("shown");
        for call in 1..=4 {
            assert_eq!(next(), (call, Some(Trouble::NoPolicy), 0));
        }
        let more = show.recv_timeout(Duration::from_millis(200));
        assert!(more.is_err(), "it was shown: {more:?}");
        troubles.send(Some(Trouble::NotLocking)).expect("send");
        assert_eq!(next(), (5, Some(Trouble::NotLocking), 7));
    }

    /// What is wrong with the policy is taken off the screen when it is over, and
    /// nothing else is.
    // Mutation check: take away whatever is shown, or go on trying to show it.
    #[test]
    fn a_trouble_that_is_over_is_taken_away() {
        use Trouble::{LockerDamaged, NoPolicy, NotLocking};
        let (troubles, received) = std::sync::mpsc::channel();
        let (shown, show) = std::sync::mpsc::channel();
        let is_there = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let there = std::sync::Arc::clone(&is_there);
        std::thread::spawn(move || {
            deliver(&received, Duration::from_millis(20), |trouble, replaces| {
                if !there.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(zbus::Error::Failure("nobody is there".to_string()));
                }
                let _ = shown.send((trouble, replaces));
                Ok(trouble.map_or(0, |_| 7))
            });
        });
        let send = |trouble| troubles.send(trouble).expect("send");
        let next = || show.recv_timeout(Duration::from_secs(5)).expect("shown");
        let nothing = || {
            let more = show.recv_timeout(Duration::from_millis(200));
            assert!(more.is_err(), "it was shown: {more:?}");
        };
        let set_there = |to| is_there.store(to, std::sync::atomic::Ordering::SeqCst);

        send(None);
        nothing();
        send(Some(LockerDamaged));
        assert_eq!(next(), (Some(LockerDamaged), 0));
        set_there(false);
        send(None);
        std::thread::sleep(Duration::from_millis(100));
        set_there(true);
        assert_eq!(next(), (None, 7));
        send(None);
        nothing();

        set_there(false);
        send(Some(NoPolicy));
        send(None);
        std::thread::sleep(Duration::from_millis(100));
        set_there(true);
        nothing();

        send(Some(NotLocking));
        assert_eq!(next(), (Some(NotLocking), 0));
        send(None);
        nothing();

        set_there(false);
        send(Some(NotLocking));
        send(None);
        std::thread::sleep(Duration::from_millis(100));
        set_there(true);
        assert_eq!(next(), (Some(NotLocking), 7), "it is not over");
    }
}
