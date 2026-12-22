//! Tell the user, on their screen, that locking does not work.
//!
//! The journal is no place for that: whoever walks away from a machine that they
//! believe to be locked does not read it.

use std::collections::{BTreeSet, HashMap};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use zbus::blocking::connection::Builder;
use zbus::zvariant::Value;

/// Why the session is not locked, from the least serious to the most.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Trouble {
    /// A setting of when to lock is damaged, and what locks stands in for it.
    PolicyDamaged,
    /// The setting that names the locker is damaged, but was read before.
    LockerRemembered,
    /// Another program has the name that `icedtea-session lock` calls.
    NameTaken,
    /// The machine slept the last time without being locked in time.
    SleptUnlocked,
    /// The locker does not lock.
    NotLocking,
    /// The settings that would name the locker cannot be read.
    NoPolicy,
    /// The setting that would name it is damaged.
    LockerDamaged,
    /// There is no `locker_command`.
    NoLocker,
}

impl Trouble {
    /// Whether it is about the policy, of which there is one, so that no two of these
    /// are true at once.
    pub(crate) fn is_with_policy(self) -> bool {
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

/// All that is wrong now. The user is told of the most serious of it.
#[derive(Default)]
pub struct Notice {
    now: Mutex<BTreeSet<Trouble>>,
    tell: OnceLock<Box<Tell>>,
}

impl Notice {
    /// Have `tell` show the user.
    pub fn tell_with(&self, tell: Box<Tell>) {
        let _ = self.tell.set(tell);
    }

    /// `trouble` is there from now on. Whether it was not before. If something came of
    /// it just now, as when the user asked for a lock, they are told `again`.
    pub fn begin(&self, trouble: Trouble, again: bool) -> bool {
        self.change(again, |now| {
            now.retain(|other| {
                *other == trouble || !(other.is_with_policy() && trouble.is_with_policy())
            });
            now.insert(trouble)
        })
    }

    /// Those that `is_over` is true of are not there any more.
    pub fn end(&self, is_over: impl Fn(Trouble) -> bool) {
        self.change(false, |now| now.retain(|trouble| !is_over(*trouble)));
    }

    fn change<T>(&self, again: bool, change: impl FnOnce(&mut BTreeSet<Trouble>) -> T) -> T {
        // Held while telling, so that what is told last is what is true.
        let mut now = self.now.lock().unwrap_or_else(|e| e.into_inner());
        let before = now.last().copied();
        let changed = change(&mut now);
        let worst = now.last().copied();
        if let Some(tell) = self.tell.get()
            && (again || worst != before)
        {
            tell(worst);
        }
        changed
    }
}

/// Whoever tells the user of this trouble, and of no other. `None` is that there is none.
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
    let troubles = Mutex::<Sender<Option<Trouble>>>::new(troubles);
    Ok(Box::new(move |trouble| {
        let troubles = troubles.lock().unwrap_or_else(|e| e.into_inner());
        let _ = troubles.send(trouble);
    }))
}

/// Show each trouble, and the last one again until that succeeds. `show` is told
/// which notification to replace, and returns the new one. For `None` it is to take
/// that one away, and returns 0, which none has.
fn deliver(
    received: &Receiver<Option<Trouble>>,
    retry: Duration,
    mut show: impl FnMut(Option<Trouble>, u32) -> zbus::Result<u32>,
) {
    let mut last = 0;
    let mut undelivered = None::<Option<Trouble>>;
    loop {
        let next = match undelivered {
            Some(_) => received.recv_timeout(retry),
            None => received.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        let (trouble, is_new) = match (next, undelivered) {
            (Ok(trouble), _) => (trouble, true),
            (Err(RecvTimeoutError::Timeout), Some(trouble)) => (trouble, false),
            _ => return,
        };
        undelivered = None;
        if trouble.is_none() && last == 0 {
            continue;
        }
        match show(trouble, last) {
            Ok(id) => last = id,
            Err(err) => {
                if is_new {
                    tracing::error!(%err, ?trouble, "cannot tell the user; trying again");
                }
                undelivered = Some(trouble);
            }
        }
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

    /// Every two troubles, begun in both orders and ended in both: the more serious one
    /// is on the screen, then the one that is left, then nothing. Of two with the policy
    /// the later one takes the place of the other.
    // Mutation check: show the one that came last, or the least serious, or take the
    // notice away with the first one that ends.
    #[test]
    fn the_most_serious_trouble_that_there_is_is_shown() {
        use Trouble::*;
        let all = [
            PolicyDamaged,
            LockerRemembered,
            NameTaken,
            SleptUnlocked,
            NotLocking,
            NoPolicy,
            LockerDamaged,
            NoLocker,
        ];
        for (i, first) in all.into_iter().enumerate() {
            for (j, second) in all.into_iter().enumerate().filter(|(j, _)| *j != i) {
                for over in [[first, second], [second, first]] {
                    let what = format!("{first:?}, {second:?}, over: {over:?}");
                    let shown = std::sync::Arc::new(Mutex::new(Vec::new()));
                    let sink = std::sync::Arc::clone(&shown);
                    let notice = Notice::default();
                    notice.tell_with(Box::new(move |trouble| {
                        sink.lock().unwrap().push(trouble);
                    }));
                    let news = || std::mem::take(&mut *shown.lock().unwrap());
                    assert!(notice.begin(first, false), "{what}");
                    assert_eq!(news(), [Some(first)], "{what}");
                    assert!(!notice.begin(first, false), "{what}");
                    assert_eq!(news(), [], "{what}");

                    let one_policy = first.is_with_policy() && second.is_with_policy();
                    let top = if one_policy || j > i { second } else { first };
                    assert!(notice.begin(second, false), "{what}");
                    let new = (top == second).then_some(Some(second));
                    assert_eq!(news(), Vec::from_iter(new), "{what}");
                    notice.begin(second, true);
                    assert_eq!(news(), [Some(top)], "{what}, again");

                    let mut left = vec![first, second];
                    left.retain(|trouble| !one_policy || *trouble == second);
                    let mut on_screen = Some(top);
                    for ended in over {
                        notice.end(|trouble| trouble == ended);
                        left.retain(|trouble| *trouble != ended);
                        let next = all.into_iter().rev().find(|t| left.contains(t));
                        let new = (next != on_screen).then_some(next);
                        assert_eq!(news(), Vec::from_iter(new), "{what}, {ended:?} ended");
                        on_screen = next;
                    }
                    assert_eq!(on_screen, None, "{what}");
                }
            }
        }
    }

    /// Also while nobody is there to show it.
    // Mutation check: go on trying to show what is over.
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

        // What is on the screen goes, though the one after it never got there.
        send(Some(NotLocking));
        assert_eq!(next(), (Some(NotLocking), 0));
        set_there(false);
        send(Some(NoPolicy));
        send(None);
        std::thread::sleep(Duration::from_millis(100));
        set_there(true);
        assert_eq!(next(), (None, 7));
        nothing();
    }
}
