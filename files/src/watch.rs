//! What changes in a folder while a window shows it, from the kernel's inotify.
//!
//! Each folder that is shown has an inotify of its own. GLib has one for the whole process, and
//! holds a lock while it asks for a watch: a folder on a disk that is gone would end watching for
//! every window (`_ih_sub_add` in its `gio/inotify/inotify-helper.c`).

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rustix::event::{EventfdFlags, PollFd, PollFlags, Timespec, eventfd, poll};
use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
use rustix::io::Errno;

use crate::listing::Id;

/// How long changes are gathered, for the first one and for those that follow without a rest. A
/// folder that something is built in, or downloaded to, is looked at once a second.
const FIRST: Duration = Duration::from_millis(100);
const MOST: Duration = Duration::from_secs(1);

/// Of more items than this at once the whole folder is read instead.
const MANY: usize = 1000;

/// Reading the whole folder again waits for this many times as long as it took, within limits.
const REST: u32 = 10;
const REST_WITHIN: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(60));

/// What has happened in a folder.
#[derive(Debug, PartialEq, Eq)]
pub enum News {
    /// Something came, went or is different by these names, and these have another name now, in
    /// this order.
    Names(HashSet<Id>, Vec<(Id, Id)>),
    /// So much, or something so large, that all of it is to be read.
    Anew,
    /// Nothing, but somebody wants to know whether this is still the folder at its path.
    Asked,
}

/// Holds a [`Watch`] back, and ends it, from another thread.
#[derive(Debug)]
pub struct Brake {
    wake: OwnedFd,
    is_off: AtomicBool,
    is_asked: AtomicBool,
    is_over: AtomicBool,
}

impl Brake {
    /// One that is on.
    fn new() -> Result<Self, Errno> {
        let flags = EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK;
        Ok(Self {
            wake: eventfd(0, flags)?,
            is_off: AtomicBool::new(false),
            is_asked: AtomicBool::new(false),
            is_over: AtomicBool::new(false),
        })
    }

    /// What was told last has been seen: there can be more.
    pub fn release(&self) {
        self.is_off.store(true, Ordering::Release);
        self.wake();
    }

    /// Have [`News::Asked`] come, once it is off.
    pub fn ask(&self) {
        self.is_asked.store(true, Ordering::Release);
        self.wake();
    }

    /// Nobody wants to know any more.
    pub fn end(&self) {
        self.is_over.store(true, Ordering::Release);
        self.wake();
    }

    fn wake(&self) {
        // It fails only if it is to wake already.
        let _ = rustix::io::write(&self.wake, &1_u64.to_ne_bytes());
    }

    fn is_over(&self) -> bool {
        self.is_over.load(Ordering::Acquire)
    }

    /// Sleep until something is done to the brake, or `other` has something to read, or the time
    /// is over.
    fn sleep(&self, other: Option<&OwnedFd>, time: Option<Duration>) {
        let time = time.map(|time| Timespec {
            tv_sec: i64::try_from(time.as_secs()).unwrap_or(i64::MAX),
            tv_nsec: time.subsec_nanos().into(),
        });
        let wake = PollFd::new(&self.wake, PollFlags::IN);
        let mut all: Vec<_> = [wake]
            .into_iter()
            .chain(other.map(|other| PollFd::new(other, PollFlags::IN)))
            .collect();
        let _ = poll(&mut all, time.as_ref());
        let _ = rustix::io::read(&self.wake, &mut [0_u8; 8]);
    }

    /// Sleep for `time`, or until the end.
    fn rest(&self, time: Duration) {
        let until = Instant::now() + time;
        while !self.is_over() {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            self.sleep(None, Some(left));
        }
    }
}

/// Which folder is at a path, whatever it is called.
fn which(path: &Path) -> Option<(u64, u64)> {
    let stat = rustix::fs::stat(path).ok()?;
    Some((stat.st_dev, stat.st_ino))
}

/// A folder that is watched, and nothing below it.
pub struct Watch {
    inotify: OwnedFd,
    brake: Arc<Brake>,
    of: Option<(u64, u64)>,
    /// How long changes were gathered last, and when that was.
    gathered: (Duration, Option<Instant>),
    /// Before this all of it is not to be read again.
    rests_until: Instant,
}

impl Watch {
    /// Watch the folder at `path`. To be asked before it is read, or what changes meanwhile is
    /// lost. It may take for ever, as reading it may. It fails if the user has no watches left.
    pub fn on(path: &Path) -> Result<Self, Errno> {
        let inotify = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
        let flags = WatchFlags::CREATE
            | WatchFlags::DELETE
            | WatchFlags::MOVED_FROM
            | WatchFlags::MOVED_TO
            | WatchFlags::MODIFY
            | WatchFlags::ATTRIB
            | WatchFlags::DELETE_SELF
            | WatchFlags::MOVE_SELF
            | WatchFlags::ONLYDIR
            | WatchFlags::EXCL_UNLINK;
        inotify::add_watch(&inotify, path, flags)?;
        Ok(Self {
            inotify,
            brake: Arc::new(Brake::new()?),
            of: which(path),
            gathered: (Duration::ZERO, None),
            rests_until: Instant::now(),
        })
    }

    #[must_use]
    pub fn brake(&self) -> Arc<Brake> {
        Arc::clone(&self.brake)
    }

    /// It took so long to read the folder just now.
    pub fn was_read_in(&mut self, took: Duration) {
        let rest = took.saturating_mul(REST);
        self.rests_until = Instant::now() + rest.clamp(REST_WITHIN.0, REST_WITHIN.1);
    }

    /// Whether the folder at `path` is the one that is watched. Another one may have taken its
    /// place, or one above it has another name.
    #[must_use]
    pub fn is_at(&self, path: &Path) -> bool {
        self.of.is_some() && which(path) == self.of
    }

    /// Wait for something to happen that is to be told of. `None` at the end. After each time it
    /// takes [`Brake::release`] to go on: what happens meanwhile is left with the kernel, and
    /// wakes nobody.
    pub fn wait(&mut self) -> Option<News> {
        while !self.brake.is_over() && !self.brake.is_off.load(Ordering::Acquire) {
            self.brake.sleep(None, None);
        }
        loop {
            // Each time before it sleeps: what wakes it does so once.
            if self.brake.is_over() {
                return None;
            }
            if self.brake.is_asked.swap(false, Ordering::AcqRel) {
                self.brake.is_off.store(false, Ordering::Release);
                return Some(News::Asked);
            }
            if !self.has_some() {
                self.brake.sleep(Some(&self.inotify), None);
                continue;
            }
            let rest = self.next_rest();
            self.brake.rest(rest);
            self.gathered.1 = Some(Instant::now());
            let news = self.gather();
            if self.brake.is_over() {
                return None;
            }
            let Some(news) = news else {
                continue;
            };
            self.brake.is_off.store(false, Ordering::Release);
            return Some(news);
        }
    }

    fn has_some(&self) -> bool {
        let now = Timespec::default();
        let mut fds = [PollFd::new(&self.inotify, PollFlags::IN)];
        matches!(poll(&mut fds, Some(&now)), Ok(1..))
    }

    /// Twice as long as the last time, if there was no rest since.
    fn next_rest(&mut self) -> Duration {
        let (last, at) = self.gathered;
        let is_going_on = at.is_some_and(|at| at.elapsed() < last + MOST);
        let next = match is_going_on {
            true => (2 * last).clamp(FIRST, MOST),
            false => FIRST,
        };
        self.gathered.0 = next;
        next
    }

    /// All that has happened by now.
    fn gather(&self) -> Option<News> {
        let mut heard = Heard::default();
        let mut buffer = [MaybeUninit::uninit(); 8192];
        let mut events = inotify::Reader::new(&self.inotify, &mut buffer);
        while let Ok(event) = events.next() {
            let name = event.file_name().map(|name| name.to_bytes());
            heard.event(event.events(), event.cookie(), name);
            if heard.is_gone {
                return Some(News::Anew);
            }
            if heard.is_much() {
                let rests = self.rests_until;
                self.brake
                    .rest(rests.saturating_duration_since(Instant::now()));
                return Some(News::Anew);
            }
        }
        heard.news()
    }
}

#[derive(Default)]
struct Heard {
    names: HashSet<Id>,
    /// Who has left with which cookie.
    left: HashMap<u32, Id>,
    renamed: Vec<(Id, Id)>,
    /// Some of it is lost.
    is_lost: bool,
    /// The folder is elsewhere, or nowhere.
    is_gone: bool,
}

impl Heard {
    fn event(&mut self, what: ReadFlags, cookie: u32, name: Option<&[u8]>) {
        let gone =
            ReadFlags::DELETE_SELF | ReadFlags::MOVE_SELF | ReadFlags::UNMOUNT | ReadFlags::IGNORED;
        self.is_gone |= what.intersects(gone);
        self.is_lost |= what.contains(ReadFlags::QUEUE_OVERFLOW);
        // Without a name it is about the folder itself.
        let Some(name) = name.filter(|name| !name.is_empty()) else {
            return;
        };
        let id: Id = Arc::from(OsStr::from_bytes(name));
        if what.contains(ReadFlags::MOVED_FROM) {
            self.left.insert(cookie, Arc::clone(&id));
        }
        if what.contains(ReadFlags::MOVED_TO)
            && let Some(from) = self.left.remove(&cookie)
        {
            self.renamed.push((from, Arc::clone(&id)));
        }
        self.names.insert(id);
    }

    fn is_much(&self) -> bool {
        self.is_lost || self.names.len() > MANY
    }

    fn news(self) -> Option<News> {
        (!self.names.is_empty()).then_some(News::Names(self.names, self.renamed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::thread::JoinHandle;

    fn names(of: &[&str]) -> HashSet<Id> {
        of.iter().map(|name| Id::from(OsStr::new(name))).collect()
    }

    /// Wait on another thread, as nothing may come.
    fn waiting(mut watch: Watch) -> JoinHandle<(Option<News>, Watch)> {
        std::thread::spawn(move || (watch.wait(), watch))
    }

    fn is_waiting<T>(thread: &JoinHandle<T>) -> bool {
        std::thread::sleep(Duration::from_millis(400));
        !thread.is_finished()
    }

    /// What is done while the brake is on is told of at once when it is released, and the end
    /// needs no release.
    // Mutation checks: do not wait for the brake; do not put it on again; have only the brake end
    // it.
    #[test]
    fn nothing_comes_before_the_last_was_seen() {
        let dir = tempfile::tempdir().expect("a folder");
        let watch = Watch::on(dir.path()).expect("watched");
        let brake = watch.brake();
        fs::write(dir.path().join("a"), "").expect("written");
        let thread = waiting(watch);
        assert!(is_waiting(&thread), "the brake is on");
        brake.release();
        let (news, watch) = thread.join().expect("no panic");
        assert_eq!(news, Some(News::Names(names(&["a"]), Vec::new())));

        fs::rename(dir.path().join("a"), dir.path().join("b")).expect("renamed");
        fs::create_dir(dir.path().join("c")).expect("made");
        let thread = waiting(watch);
        assert!(is_waiting(&thread), "the brake is on again");
        brake.release();
        let (news, watch) = thread.join().expect("no panic");
        let renamed = vec![(OsStr::new("a").into(), OsStr::new("b").into())];
        assert_eq!(news, Some(News::Names(names(&["a", "b", "c"]), renamed)));

        let thread = waiting(watch);
        brake.end();
        assert!(thread.join().expect("no panic").0.is_none());
    }

    /// What is below a folder is not told of, and one that is not there any more is read again.
    // Mutation checks: leave out the events of the folder itself; take what is at the path for the
    // folder that is watched.
    #[test]
    fn a_folder_that_goes_is_read_anew() {
        let dir = tempfile::tempdir().expect("a folder");
        let path = dir.path().join("above/it");
        fs::create_dir_all(path.join("below")).expect("made");
        let watch = Watch::on(&path).expect("watched");
        watch.brake().release();
        assert!(watch.is_at(&path));
        fs::write(path.join("below/a"), "").expect("written");
        let thread = waiting(watch);
        assert!(is_waiting(&thread), "it is below");
        fs::rename(&path, dir.path().join("other")).expect("moved");
        let (news, _) = thread.join().expect("no panic");
        assert_eq!(news, Some(News::Anew));

        // The folder above has another name: nobody is told of that.
        let path = dir.path().join("above/new");
        fs::create_dir(&path).expect("made");
        let watch = Watch::on(&path).expect("watched");
        fs::rename(dir.path().join("above"), dir.path().join("moved")).expect("moved");
        fs::create_dir_all(&path).expect("made");
        assert!(!watch.is_at(&path));
    }

    /// Of very many changes the folder is read again, and that waits for longer if it took long.
    // Mutation checks: gather all of them; do not wait.
    #[test]
    fn very_many_changes_are_one() {
        let dir = tempfile::tempdir().expect("a folder");
        let mut watch = Watch::on(dir.path()).expect("watched");
        watch.was_read_in(Duration::from_millis(200));
        watch.brake().release();
        let start = Instant::now();
        for at in 0..=MANY {
            fs::write(dir.path().join(at.to_string()), "").expect("written");
        }
        assert_eq!(watch.wait(), Some(News::Anew));
        assert!(start.elapsed() > Duration::from_millis(1900), "{start:?}");
    }

    /// Changes that do not end are told of ever less often, and the first after a rest soon.
    // Mutation checks: always take the first time; do not begin again.
    #[test]
    fn what_goes_on_is_told_of_once_a_second() {
        let dir = tempfile::tempdir().expect("a folder");
        let mut watch = Watch::on(dir.path()).expect("watched");
        let mut rest = || {
            watch.gathered.1 = Some(Instant::now());
            watch.next_rest().as_millis()
        };
        let rests = [rest(), rest(), rest(), rest(), rest(), rest()];
        assert_eq!(rests, [100, 200, 400, 800, 1000, 1000]);
        watch.gathered.1 = Instant::now().checked_sub(3 * MOST);
        assert_eq!(watch.next_rest(), FIRST);
    }

    /// The kernel keeps so many events for one that does not ask, and says if it was more.
    // Mutation check: go by the names that are there.
    #[test]
    fn what_is_lost_is_read_anew() {
        let mut heard = Heard::default();
        heard.event(ReadFlags::CREATE, 0, Some(b"a"));
        assert!(!heard.is_much());
        heard.event(ReadFlags::QUEUE_OVERFLOW, 0, None);
        assert!(heard.is_much());
    }
}
