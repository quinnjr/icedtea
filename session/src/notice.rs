//! Tell the user, on their screen, that locking does not work.
//!
//! The journal is no place for that: whoever walks away from a machine that they
//! believe to be locked does not read it.

use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io::{Read as _, Seek as _, Write as _};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use icedtea_registry_schema::Power;
use zbus::blocking::Connection;
use zbus::connection::Builder;
use zbus::zvariant::Value;

/// When the session is locked without anyone asking for it, by the settings that are in
/// force: with what stands in for a damaged one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Locks {
    pub when_idle: bool,
    pub before_sleep: bool,
}

impl Locks {
    /// All there are.
    pub const ALL: [Locks; 4] = [
        Self::new(false, false),
        Self::new(true, false),
        Self::new(false, true),
        Self::new(true, true),
    ];

    const fn new(when_idle: bool, before_sleep: bool) -> Self {
        Self {
            when_idle,
            before_sleep,
        }
    }

    #[must_use]
    pub fn of(power: &Power) -> Self {
        let has_locker = power.locker_command.is_some();
        Self::new(
            has_locker && power.lock_idle_timeout_ms.is_some(),
            has_locker && power.lock_before_sleep,
        )
    }

    fn text(self) -> Option<&'static str> {
        match (self.when_idle, self.before_sleep) {
            (true, true) => Some("locks when idle and before sleep"),
            (true, false) => Some("locks when idle"),
            (false, true) => Some("locks before sleep"),
            (false, false) => None,
        }
    }
}

/// Why the session is not locked, from the least serious to the most.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Trouble {
    /// A setting of when to lock is damaged, and what locks stands in for it.
    PolicyDamaged,
    /// The setting that names the locker is damaged, but was read before.
    LockerRemembered,
    /// The daemon does not answer whoever asks it for a lock, and says so in its place.
    NoAnswer,
    /// There is no daemon, as whoever asks it for a lock says in its place.
    NoDaemon,
    /// Whoever answers did not take the request, as whoever asked says in its place.
    Refused,
    /// Another program has the name that `icedtea-session lock` calls.
    NameTaken,
    /// The machine may have slept the last time without being locked before.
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
    /// All there are, in their order.
    pub const ALL: [Trouble; 11] = [
        Self::PolicyDamaged,
        Self::LockerRemembered,
        Self::NoAnswer,
        Self::NoDaemon,
        Self::Refused,
        Self::NameTaken,
        Self::SleptUnlocked,
        Self::NotLocking,
        Self::NoPolicy,
        Self::LockerDamaged,
        Self::NoLocker,
    ];

    /// Whether it is about the policy, of which there is one, so that no two of these
    /// are true at once.
    pub(crate) fn is_with_policy(self) -> bool {
        match self {
            Self::NoLocker
            | Self::NoPolicy
            | Self::LockerDamaged
            | Self::LockerRemembered
            | Self::PolicyDamaged => true,
            Self::NotLocking
            | Self::SleptUnlocked
            | Self::NameTaken
            | Self::NoAnswer
            | Self::NoDaemon
            | Self::Refused => false,
        }
    }

    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            Self::NameTaken => "Locking may not work",
            Self::NoAnswer => "This computer may not be locked",
            Self::SleptUnlocked => "This computer may not have been locked",
            Self::LockerRemembered | Self::PolicyDamaged => "A lock setting is damaged",
            _ => "This computer is not locked",
        }
    }

    /// What to do about it comes first. It has to fit on a notification, which cuts off
    /// what is more than four lines. It promises no lock that `locks` does not have.
    #[must_use]
    pub fn text(self, locks: Locks) -> String {
        let text = match self {
            Self::NoLocker => {
                "Set a lock command in the power settings to lock this computer. There is none."
            }
            Self::NoPolicy => {
                "The settings cannot be read, so it is not known how to lock it. A lock that was asked for is tried once they can be."
            }
            Self::LockerDamaged => {
                "Run “registry unset /org/icedtea/power/locker_command”, then set the lock command again. It is damaged."
            }
            Self::LockerRemembered => {
                "Run “registry unset /org/icedtea/power/locker_command”, then set it again. The old one works until you log out."
            }
            Self::PolicyDamaged => {
                let until = locks.text().unwrap_or("does not lock by itself");
                return format!(
                    "Run “registry reset /org/icedtea/power”, then set all lock settings again. Until then it {until}."
                );
            }
            Self::NotLocking => {
                "Check the lock command in the power settings. It was tried and did not lock."
            }
            Self::NoAnswer => {
                "Look at the screen before you leave. What locks it does not answer. It may still lock."
            }
            Self::NoDaemon => {
                "Try again in a moment, and look at the screen before you leave. What locks it has stopped."
            }
            Self::Refused => {
                "Try again, and look at the screen before you leave. The request to lock it was refused."
            }
            Self::SleptUnlocked => {
                "This computer may have gone to sleep before its screen was locked."
            }
            Self::NameTaken => {
                let still = locks.text().map(|locks| format!(" It still {locks}."));
                return format!(
                    "A key or a menu may not lock it, as another program answers to them.{}",
                    still.unwrap_or_default()
                );
            }
        };
        text.to_string()
    }

    /// Whether there is nothing wrong in that with these settings.
    fn is_moot(self, locks: Option<Locks>) -> bool {
        self == Self::SleptUnlocked && locks.is_some_and(|locks| !locks.before_sleep)
    }
}

/// What the user is told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Warning {
    pub trouble: Trouble,
    pub text: String,
}

#[derive(Default)]
struct Now {
    troubles: BTreeSet<Trouble>,
    /// By the policy there is, if it is known.
    locks: Option<Locks>,
}

impl Now {
    fn worst(&self) -> Option<Warning> {
        self.troubles.last().map(|&trouble| Warning {
            trouble,
            text: trouble.text(self.locks.unwrap_or_default()),
        })
    }
}

/// All that is wrong now. The user is told of the most serious of it.
#[derive(Default)]
pub struct Notice {
    now: Mutex<Now>,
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
        self.change(|now| {
            if trouble.is_moot(now.locks) {
                return (false, false);
            }
            now.troubles.retain(|other| {
                *other == trouble || !(other.is_with_policy() && trouble.is_with_policy())
            });
            (now.troubles.insert(trouble), again)
        })
    }

    /// There is another policy, with which it locks like this, if that is known, and
    /// `trouble` is with it. Those that `is_over` is true of were with the one before.
    pub(crate) fn follow(
        &self,
        locks: Option<Locks>,
        trouble: Option<Trouble>,
        is_over: impl Fn(Trouble) -> bool,
    ) {
        self.change(|now| {
            now.locks = locks;
            now.troubles.retain(|other| {
                let is_old = other.is_with_policy() || is_over(*other);
                !is_old && !other.is_moot(locks)
            });
            now.troubles.extend(trouble);
            ((), false)
        });
    }

    /// Those that `is_over` is true of are not there any more.
    pub fn end(&self, is_over: impl Fn(Trouble) -> bool) {
        self.change(|now| {
            now.troubles.retain(|trouble| !is_over(*trouble));
            ((), false)
        });
    }

    /// `change` also returns whether to tell the user of what they were told of before.
    fn change<T>(&self, change: impl FnOnce(&mut Now) -> (T, bool)) -> T {
        // Held while telling, so that what is told last is what is true.
        let mut now = self.now.lock().unwrap_or_else(|e| e.into_inner());
        let before = now.worst();
        let (changed, again) = change(&mut now);
        let worst = now.worst();
        if let Some(tell) = self.tell.get()
            && (again || worst != before)
        {
            tell(worst);
        }
        changed
    }
}

/// Whoever tells the user of this trouble, and of no other. `None` is that there is none.
pub type Tell = dyn Fn(Option<Warning>) + Send + Sync;

/// How long to wait for a notification daemon that was not there.
const RETRY: Duration = Duration::from_secs(5);

/// How long the notification daemon has for an answer.
const ANSWER: Duration = Duration::from_secs(5);

/// One that shows a notification. It does not wait for that: the notification
/// daemon may hang, or not be there yet.
pub fn notifier() -> std::io::Result<Box<Tell>> {
    let (troubles, received) = std::sync::mpsc::channel::<Option<Warning>>();
    std::thread::Builder::new()
        .name("icedtea-session-notice".to_string())
        .spawn(move || {
            deliver(&received, RETRY, |warning, replaces| {
                show(&open()?, warning.map(Note::of), replaces)
            })
        })?;
    let troubles = Mutex::<Sender<Option<Warning>>>::new(troubles);
    Ok(Box::new(move |trouble| {
        let troubles = troubles.lock().unwrap_or_else(|e| e.into_inner());
        let _ = troubles.send(trouble);
    }))
}

/// Have the user know of what `decide` returns, and of nothing else that a request for a lock has
/// told them, whichever program that was: there is one such notification. `decide` is called when
/// nobody else can change that any more. So once it is locked, the last one to take it away is
/// after all that did not know.
///
/// # Errors
///
/// When there is no notification daemon, or it does not answer.
pub fn tell_of_request(decide: impl FnOnce() -> Option<Trouble>) -> zbus::Result<()> {
    change_told(|_| Some(decide()))
}

/// Take away what a request for a lock has told the user, if the screen `is_locked`, or if it
/// says that a request waits which has been ended since, as with the compositor it came from.
///
/// # Errors
///
/// As [`tell_of_request`].
pub fn take_back(is_locked: bool) -> zbus::Result<()> {
    change_told(|last| {
        let waits = last.split(' ').nth(2);
        let is_gone = waits.is_some_and(|pid| !std::path::Path::new("/proc").join(pid).exists());
        (is_locked || is_gone).then_some(None)
    })
}

/// `decide` is given what was told last, and returns what to tell, if not that.
fn change_told(decide: impl FnOnce(&str) -> Option<Option<Trouble>>) -> zbus::Result<()> {
    let warn = |trouble: Trouble| {
        let text = trouble.text(Locks::default());
        Note::of(Warning { trouble, text })
    };
    let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") else {
        // Better one too many than none.
        return match decide("").flatten() {
            Some(trouble) => show(&open()?, Some(warn(trouble)), 0).map(|_| ()),
            None => Ok(()),
        };
    };
    let path = std::path::Path::new(&dir).join("icedtea-session-notice");
    let mut file = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    file.lock()?;
    // The connection of the daemon that shows it, its number there, and the process that waits
    // if it says that one does.
    let mut last = String::new();
    file.read_to_string(&mut last)?;
    let Some(trouble) = decide(&last) else {
        return Ok(());
    };
    if trouble.is_none() && last.is_empty() {
        return Ok(());
    }
    let bus = open()?;
    let dbus = "org.freedesktop.DBus";
    let owner: String = bus
        .call_method(
            Some(dbus),
            "/org/freedesktop/DBus",
            Some(dbus),
            "GetNameOwner",
            &NAME,
        )?
        .body()
        .deserialize()?;
    // One that was started since gives the same number to somebody else's.
    let id = last.strip_prefix(&format!("{owner} "));
    let id = id.and_then(|id| id.split(' ').next()?.parse().ok());
    let id = id.unwrap_or(0);
    let shown = match (trouble, id) {
        (None, 0) => 0,
        _ => show(&bus, trouble.map(warn), id)?,
    };
    file.rewind()?;
    file.set_len(0)?;
    if shown != 0 {
        write!(file, "{owner} {shown}")?;
        if trouble == Some(Trouble::NoAnswer) {
            write!(file, " {}", std::process::id())?;
        }
    }
    Ok(())
}

/// Tell the user that the request for `member`, which is not for a lock, is withdrawn.
///
/// # Errors
///
/// When there is no notification daemon, or it does not answer.
pub fn tell_given_up(member: &str) -> zbus::Result<()> {
    let title = match member {
        "PowerOff" => "Shut down was given up",
        "Reboot" => "Restart was given up",
        "Suspend" => "Suspend was given up",
        "Hibernate" => "Hibernate was given up",
        _ => "Log out was given up",
    };
    let note = Note {
        title,
        text: "There was no answer in time. Ask again if you still want it.".to_string(),
        stays: false,
    };
    show(&open()?, Some(note), 0).map(|_| ())
}

/// Show each trouble, and the last one again until that succeeds. `show` is told
/// which notification to replace, and returns the new one. For `None` it is to take
/// that one away, and returns 0, which none has.
fn deliver<T: Clone + std::fmt::Debug>(
    received: &Receiver<Option<T>>,
    retry: Duration,
    mut show: impl FnMut(Option<T>, u32) -> zbus::Result<u32>,
) {
    let mut last = 0;
    let mut undelivered = None::<Option<T>>;
    loop {
        let next = match &undelivered {
            Some(_) => received.recv_timeout(retry),
            None => received.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        let (trouble, is_new) = match (next, undelivered.take()) {
            (Ok(trouble), _) => (trouble, true),
            (Err(RecvTimeoutError::Timeout), Some(trouble)) => (trouble, false),
            _ => return,
        };
        if trouble.is_none() && last == 0 {
            continue;
        }
        match show(trouble.clone(), last) {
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

const NAME: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";

/// What a notification says.
struct Note {
    title: &'static str,
    text: String,
    /// Until it is dismissed or taken away.
    stays: bool,
}

impl Note {
    fn of(warning: Warning) -> Note {
        Note {
            title: warning.trouble.title(),
            text: warning.text,
            stays: true,
        }
    }
}

/// The bus, if there is a notification daemon that answers.
///
/// One that hangs is told of nothing. It would get it with each try, and show them all if it
/// ever went on.
fn open() -> zbus::Result<Connection> {
    let bus = icedtea_registry::bus::connect(Builder::session()?, ANSWER)?;
    match bus.call_method(Some(NAME), PATH, Some(NAME), "GetServerInformation", &()) {
        // That it does not know the question is an answer.
        Ok(_) | Err(zbus::Error::MethodError(..)) => Ok(bus),
        Err(err) => Err(err),
    }
}

/// Replaces the one before, which is taken away for `None`. Returns the one that is shown then.
fn show(bus: &Connection, note: Option<Note>, replaces: u32) -> zbus::Result<u32> {
    let Some(Note { title, text, stays }) = note else {
        return match bus.call_method(Some(NAME), PATH, Some(NAME), "CloseNotification", &replaces) {
            // It was dismissed.
            Ok(_) | Err(zbus::Error::MethodError(..)) => Ok(0),
            Err(err) => Err(err),
        };
    };
    let (urgency, timeout) = if stays { (2, 0_i32) } else { (1, -1) };
    let hints = HashMap::from([("urgency", Value::U8(urgency))]);
    let actions: [&str; 0] = [];
    let content = (
        "icedtea",
        replaces,
        "dialog-warning",
        title,
        text,
        &actions[..],
        hints,
        timeout,
    );
    bus.call_method(Some(NAME), PATH, Some(NAME), "Notify", &content)?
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
        let all = Trouble::ALL;
        assert!(all.is_sorted());
        for (i, first) in all.into_iter().enumerate() {
            for (j, second) in all.into_iter().enumerate().filter(|(j, _)| *j != i) {
                for over in [[first, second], [second, first]] {
                    let what = format!("{first:?}, {second:?}, over: {over:?}");
                    let shown = std::sync::Arc::new(Mutex::new(Vec::new()));
                    let sink = std::sync::Arc::clone(&shown);
                    let notice = Notice::default();
                    notice.tell_with(Box::new(move |told| {
                        sink.lock().unwrap().push(told.map(|told| told.trouble));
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

    /// The text is of the settings there are, and told anew when they lock otherwise, if
    /// it says so. That it slept unlocked is no trouble for who wants that.
    // Mutation check: go by the locks from before, or tell what did not change.
    #[test]
    fn what_is_promised_is_what_the_settings_do() {
        for trouble in Trouble::ALL {
            for before in Locks::ALL {
                for after in Locks::ALL {
                    let what = format!("{trouble:?}, {before:?}, {after:?}");
                    let shown = std::sync::Arc::new(Mutex::new(Vec::new()));
                    let sink = std::sync::Arc::clone(&shown);
                    let notice = Notice::default();
                    notice.tell_with(Box::new(move |told| sink.lock().unwrap().push(told)));
                    let news = || std::mem::take(&mut *shown.lock().unwrap());
                    let with = trouble.is_with_policy().then_some(trouble);
                    let warning = |locks: Locks| {
                        let is_there = trouble != Trouble::SleptUnlocked || locks.before_sleep;
                        is_there.then(|| {
                            let text = trouble.text(locks);
                            let promises = ["when idle", "before sleep"].map(|w| text.contains(w));
                            if promises != [false, false] {
                                assert_eq!(promises, [locks.when_idle, locks.before_sleep]);
                            }
                            Warning { trouble, text }
                        })
                    };

                    notice.follow(Some(before), with, |_| false);
                    notice.begin(trouble, false);
                    let first = warning(before);
                    let told: Vec<_> = first.iter().cloned().map(Some).collect();
                    assert_eq!(news(), told, "{what}");
                    notice.follow(Some(after), with, |_| false);
                    let next = warning(after).filter(|_| first.is_some());
                    let told = (next != first).then_some(next);
                    assert_eq!(news(), Vec::from_iter(told), "{what}");
                }
            }
        }
        let texts = |trouble: Trouble| Locks::ALL.map(|locks| trouble.text(locks));
        for trouble in [Trouble::PolicyDamaged, Trouble::NameTaken] {
            let texts = std::collections::HashSet::from(texts(trouble));
            assert_eq!(texts.len(), Locks::ALL.len(), "{trouble:?}: {texts:?}");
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
