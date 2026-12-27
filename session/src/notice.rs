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

use icedtea_bus::{Connection, answered};
use icedtea_registry_schema::Power;
use zbus::Variant;
use zbus::connection::Builder;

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

    /// `has_locker` is whether there is one that could unlock again.
    #[must_use]
    pub fn of(power: &Power, has_locker: bool) -> Self {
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

/// What it says as long as that is so.
pub const NOT_LOCKED: &str = "This computer is not locked";

/// Why the session is not locked, from the least serious to the most.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Trouble {
    /// A setting of when to lock is damaged, and what locks stands in for it.
    PolicyDamaged,
    /// The setting that names the locker is damaged, but was read before.
    LockerRemembered,
    /// Another program has the name that `icedtea-session lock` calls.
    NameTaken,
    /// The machine may have slept the last time without being locked before.
    SleptUnlocked,
    /// The locker does not lock.
    NotLocking,
    /// The desktop's own locker says that it could not unlock.
    LockerBroken,
    /// It said so when it was to lock.
    CannotUnlock,
    /// The settings that would name the locker cannot be read.
    NoPolicy,
    /// The setting that would name it is damaged.
    LockerDamaged,
    /// It names the desktop's own, which has no service of PAM.
    NoService,
    /// There is no `locker_command`.
    NoLocker,
}

impl Trouble {
    /// All there are, in their order.
    pub const ALL: [Trouble; 11] = [
        Self::PolicyDamaged,
        Self::LockerRemembered,
        Self::NameTaken,
        Self::SleptUnlocked,
        Self::NotLocking,
        Self::LockerBroken,
        Self::CannotUnlock,
        Self::NoPolicy,
        Self::LockerDamaged,
        Self::NoService,
        Self::NoLocker,
    ];

    /// Whether it is about the policy, of which there is one, so that no two of these
    /// are true at once.
    pub(crate) fn is_with_policy(self) -> bool {
        match self {
            Self::NoLocker
            | Self::NoService
            | Self::NoPolicy
            | Self::LockerDamaged
            | Self::LockerRemembered
            | Self::PolicyDamaged => true,
            Self::NotLocking
            | Self::LockerBroken
            | Self::CannotUnlock
            | Self::SleptUnlocked
            | Self::NameTaken => false,
        }
    }

    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            Self::NameTaken => "Locking may not work",
            Self::SleptUnlocked => "This computer may not have been locked",
            Self::LockerBroken => "The lock screen does not work",
            Self::LockerRemembered | Self::PolicyDamaged => "A lock setting is damaged",
            _ => NOT_LOCKED,
        }
    }

    /// What to do about it comes first. It has to fit on a notification, which cuts off
    /// what is more than four lines. It promises no lock that `locks` does not have.
    #[must_use]
    pub fn text(self, locks: Locks) -> String {
        let text = match self {
            Self::NoLocker => {
                "Run “registry unset /org/icedtea/power/locker_command” for the desktop's own lock screen, or set another. None is set."
            }
            Self::NoService => {
                "Install /etc/pam.d/icedtea-locker, which is a part of the desktop. Without that file the lock screen could not check your password."
            }
            Self::NoPolicy => {
                "The settings cannot be read, so it is not known how to lock it. A lock that was asked for is tried once they can be."
            }
            Self::LockerDamaged => {
                "Run “registry unset /org/icedtea/power/locker_command” for the desktop's own lock screen, or set another. It is damaged."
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
                "Look at “registry get /org/icedtea/power/locker_command”. This lock command was tried and did not lock."
            }
            // The compositor locks before sleep all the same.
            Self::LockerBroken if locks.before_sleep => {
                "Repair icedtea-locker or its file in /etc/pam.d, or run “registry set /org/icedtea/power/lock_before_sleep false” to get in after a sleep."
            }
            Self::LockerBroken => {
                "Repair icedtea-locker or its file in /etc/pam.d. It could not check your password, so it does not lock."
            }
            Self::CannotUnlock => {
                "Repair /etc/pam.d/icedtea-locker or what it includes. The lock screen could not check your password, so it did not lock."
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
        locks.is_some_and(|locks| match self {
            Self::SleptUnlocked => !locks.before_sleep,
            // Who only locks by hand hears of it then.
            Self::LockerBroken => locks == Locks::default(),
            _ => false,
        })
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

    pub(crate) fn has(&self, trouble: Trouble) -> bool {
        let now = self.now.lock().unwrap_or_else(|e| e.into_inner());
        now.troubles.contains(&trouble)
    }

    /// Those that `is_over` is true of are not there any more.
    pub fn end(&self, is_over: impl Fn(Trouble) -> bool) {
        self.change(|now| {
            now.troubles.retain(|trouble| !is_over(*trouble));
            ((), false)
        });
    }

    /// Why there is nothing to lock with, if the user is told, and whether that is so for as long
    /// as nobody changes the settings. While they cannot be read, they may come at any time.
    pub(crate) fn why_no_locker(&self) -> Option<(String, bool)> {
        let now = self.now.lock().unwrap_or_else(|e| e.into_inner());
        let worst = now.worst().filter(|_| self.tell.get().is_some())?;
        let is_that = worst.trouble.is_with_policy() && worst.trouble.title() == NOT_LOCKED;
        is_that.then_some((worst.text, worst.trouble != Trouble::NoPolicy))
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

/// Have the one notice that a lock was asked for and is not there go by what is true: there if
/// a lock was `asked` for and `is_locked` says no, whatever became of the request, and gone if it
/// says yes. Whoever changes it asks that when nobody else can change it any more.
///
/// # Errors
///
/// When there is no notification daemon, or it does not answer.
pub fn settle(asked: bool, is_locked: impl FnOnce() -> bool) -> zbus::Result<()> {
    let record = open_record();
    if let Err(err) = &record {
        tracing::warn!(%err, "it is not known whether the user was told before");
    }
    let last = record.as_ref().map_or("", |(_, last)| last);
    if !asked && last.is_empty() {
        return Ok(());
    }
    let is_locked = is_locked();
    if is_locked && last.is_empty() || !is_locked && !asked {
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
    let id = id.and_then(|id| id.parse().ok()).unwrap_or(0);
    let note = (!is_locked).then(|| Note {
        title: NOT_LOCKED.to_string(),
        text: "Look at the screen before you leave. Try again if it does not lock.".to_string(),
        // Nobody could take it away.
        stays: record.is_ok(),
    });
    let shown = match (&note, id) {
        (None, 0) => 0,
        _ => show(&bus, note, id)?,
    };
    if let Ok((mut file, _)) = record {
        file.rewind()?;
        file.set_len(0)?;
        if shown != 0 {
            write!(file, "{owner} {shown}")?;
        }
    }
    Ok(())
}

/// The file that says which notification that is: the connection of the daemon that shows it,
/// and its number there. Nobody else has it until it is closed.
fn open_record() -> std::io::Result<(File, String)> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .ok_or_else(|| std::io::Error::other("no XDG_RUNTIME_DIR"))?;
    let path = std::path::Path::new(&dir).join("icedtea-session-notice");
    let mut file = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    file.lock()?;
    let mut last = Vec::new();
    file.read_to_end(&mut last)?;
    Ok((file, String::from_utf8_lossy(&last).into_owned()))
}

/// What becomes of a request that was not carried out, as far as anybody knows.
pub enum Undone {
    /// Nobody had it in time, and nobody does it any more.
    GivenUp,
    /// It may still happen: whoever has it does not say.
    Unknown,
    /// It was refused, or did not work. This is why.
    Failed(String),
}

/// Tell the user what became of the request for `member`, which is not for a lock.
///
/// Whoever asked in a script waits for this process to end, and a notification daemon may hang: it
/// gets this one time what to show, and has [`AT_ONCE`] to say that it does.
///
/// # Errors
///
/// When it does not, or there is none.
pub fn tell_undone(member: &str, undone: Undone) -> zbus::Result<()> {
    let note = Note::of_undone(member, undone, false);
    let bus = icedtea_registry::bus::connect_shared(Builder::session(), AT_ONCE)?;
    show(&bus, Some(note), 0).map(|_| ())
}

/// The same, and it stays until the user has dismissed it: they may not be there yet.
///
/// # Errors
///
/// When it does not, or there is none.
pub fn tell_undone_until_seen(member: &str, undone: Undone) -> zbus::Result<()> {
    let note = Note::of_undone(member, undone, true);
    show(&open()?, Some(note), 0).map(|_| ())
}

/// How long to wait for the word of a notification daemon that a notification is shown.
const AT_ONCE: Duration = Duration::from_millis(500);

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
#[derive(Clone)]
struct Note {
    title: String,
    text: String,
    /// Until it is dismissed or taken away.
    stays: bool,
}

impl Note {
    /// See [`tell_undone`].
    fn of_undone(member: &str, undone: Undone, stays: bool) -> Note {
        let name = match member {
            "PowerOff" => "Shut down",
            "Reboot" => "Restart",
            "Suspend" => "Suspend",
            "Hibernate" => "Hibernate",
            _ => "Log out",
        };
        // The menu says the same: see `power_failure` in the shell.
        let (title, text) = match undone {
            Undone::GivenUp => (
                format!("{name} was given up"),
                "There was no answer in time. Ask again if you still want it.".to_string(),
            ),
            Undone::Unknown => (
                format!("No answer to {}", name.to_lowercase()),
                "It may still happen. Ask again if it does not.".to_string(),
            ),
            Undone::Failed(why) => (format!("Could not {}", name.to_lowercase()), why),
        };
        Note { title, text, stays }
    }

    fn of(warning: Warning) -> Note {
        Note {
            title: warning.trouble.title().to_string(),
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
    let bus = icedtea_registry::bus::connect_shared(Builder::session(), ANSWER)?;
    match bus.call_method(Some(NAME), PATH, Some(NAME), "GetServerInformation", &()) {
        // That it does not know the question is an answer.
        Err(err) if answered(&err).is_none() => Err(err),
        _ => Ok(bus),
    }
}

/// Replaces the one before, which is taken away for `None`. Returns the one that is shown then.
fn show(bus: &Connection, note: Option<Note>, replaces: u32) -> zbus::Result<u32> {
    let Some(note) = note else {
        return match bus.call_method(Some(NAME), PATH, Some(NAME), "CloseNotification", &replaces) {
            Err(err) if answered(&err).is_none() => Err(err),
            // An error if it was dismissed.
            _ => Ok(0),
        };
    };
    let content = content(note, replaces);
    bus.call_method(Some(NAME), PATH, Some(NAME), "Notify", &content)?
        .body()
        .deserialize()
}

type Hints = HashMap<&'static str, Variant<'static>>;
type Content = (
    &'static str,
    u32,
    &'static str,
    String,
    String,
    Vec<&'static str>,
    Hints,
    i32,
);

/// What `Notify` takes.
fn content(Note { title, text, stays }: Note, replaces: u32) -> Content {
    let (urgency, timeout) = if stays { (2, 0) } else { (1, -1) };
    let hints = HashMap::from([("urgency", Variant::U8(urgency))]);
    let (app, icon, actions) = ("icedtea", "dialog-warning", Vec::new());
    (app, replaces, icon, title, text, actions, hints, timeout)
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

    /// Whoever asks for a lock learns why there is none, and need not wait, unless the settings
    /// may yet come.
    // Mutation checks: wait for any of them, or for none.
    #[test]
    fn why_there_is_no_locker_ends_the_wait_unless_it_may_yet_come() {
        for trouble in Trouble::ALL {
            let notice = Notice::default();
            notice.tell_with(Box::new(|_| {}));
            notice.begin(trouble, true);
            let why = notice.why_no_locker().map(|(_, is_final)| is_final);
            let expected = match trouble {
                Trouble::NoLocker | Trouble::NoService | Trouble::LockerDamaged => Some(true),
                Trouble::NoPolicy => Some(false),
                _ => None,
            };
            assert_eq!(why, expected, "{trouble:?}");
        }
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

    /// Settings has no page for any of this, so where there is something to set, the
    /// text says with which command, which is of a key that there is.
    // Mutation checks: name a page of Settings instead; get a path wrong.
    #[test]
    fn what_to_set_is_said_with_a_command() {
        use icedtea_registry_schema::power::{LOCK_BEFORE_SLEEP, LOCKER_COMMAND};
        for trouble in Trouble::ALL {
            let text = trouble.text(Locks::ALL[0]);
            let command = text.split_once('“').and_then(|(_, it)| it.split_once('”'));
            let command: Vec<&str> = command.map_or(vec![], |(it, _)| it.split(' ').collect());
            let expected: &[&str] = match trouble {
                Trouble::NoLocker | Trouble::LockerDamaged | Trouble::LockerRemembered => {
                    &["registry", "unset", LOCKER_COMMAND]
                }
                Trouble::PolicyDamaged => &["registry", "reset", "/org/icedtea/power"],
                Trouble::NotLocking => &["registry", "get", LOCKER_COMMAND],
                Trouble::NoPolicy
                | Trouble::NoService
                | Trouble::LockerBroken
                | Trouble::CannotUnlock
                | Trouble::SleptUnlocked
                | Trouble::NameTaken => &[],
            };
            assert_eq!(command, expected, "{text}");
        }
        let text = Trouble::LockerBroken.text(Locks::ALL[2]);
        let command = format!("“registry set {LOCK_BEFORE_SLEEP} false”");
        assert!(text.contains(&command), "{text}");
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
                        let is_there = match trouble {
                            Trouble::SleptUnlocked => locks.before_sleep,
                            Trouble::LockerBroken => locks.before_sleep || locks.when_idle,
                            _ => true,
                        };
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
