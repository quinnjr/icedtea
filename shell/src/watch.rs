//! News of the themes that are installed or removed while the shell is there.
//!
//! The kernel tells of what comes and goes in the dirs that themes are in, and wakes nobody
//! otherwise. It does not tell of what is further down, and a theme is there before all of its
//! files are: so after some news there are a few more looks, and then none.

use std::collections::{BTreeSet, HashMap};
use std::ffi::{CStr, OsString};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use icedtea_ui::icons::installed::ThemeDirs;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
use rustix::io::Errno;

/// How long after some news it is looked again, each after the one before.
const PAUSES: [Duration; 6] = {
    let seconds = Duration::from_secs;
    [
        seconds(1),
        seconds(2),
        seconds(4),
        seconds(8),
        seconds(16),
        seconds(32),
    ]
};

/// Call `news` whenever a theme may have come or gone, until it says that nobody hears it.
pub fn roots(news: impl Fn() -> bool) {
    let dirs = ThemeDirs::from_env();
    let all: BTreeSet<_> = [dirs.gtk, dirs.icons, dirs.pointers]
        .into_iter()
        .flatten()
        .collect();
    if let Err(err) = watch(|| Watched::new(&all), &PAUSES, news) {
        tracing::warn!(%err, "a theme that is installed is only seen at the next change");
    }
}

/// `start` begins to watch. It is called again for every look, as dirs may have come that were not
/// there to be watched.
fn watch(
    start: impl Fn() -> Result<Watched, Errno>,
    pauses: &[Duration],
    news: impl Fn() -> bool,
) -> Result<(), Errno> {
    let mut watched = start()?;
    let mut left_over = [].iter();
    let mut next: Option<Instant> = None;
    loop {
        let left = next.map(|next| next.saturating_duration_since(Instant::now()));
        let left = left.and_then(|left| Timespec::try_from(left).ok());
        let mut fds = [PollFd::new(&watched.inotify, PollFlags::IN)];
        match poll(&mut fds, left.as_ref()) {
            Err(Errno::INTR) => continue,
            Err(err) => return Err(err),
            Ok(0) => {
                // What is new until now is seen by whoever looks after this.
                match start() {
                    Ok(new) => watched = new,
                    // There may be too many that watch. The old one still sees what it saw.
                    Err(err) => tracing::warn!(%err, "a new dir for themes is not watched yet"),
                }
                if !news() {
                    return Ok(());
                }
            }
            Ok(_) if watched.has_news()? => left_over = pauses.iter(),
            Ok(_) => continue,
        }
        next = left_over.next().map(|pause| Instant::now() + *pause);
    }
}

struct Watched {
    inotify: OwnedFd,
    /// The names that matter in each dir, or none for all of them.
    names: HashMap<i32, Option<BTreeSet<OsString>>>,
}

impl Watched {
    /// Watch `dirs`, and for each that is not there the nearest one above it.
    fn new(dirs: &BTreeSet<PathBuf>) -> Result<Watched, Errno> {
        let kinds = WatchFlags::CREATE
            | WatchFlags::DELETE
            | WatchFlags::MOVED_FROM
            | WatchFlags::MOVED_TO
            | WatchFlags::DELETE_SELF
            | WatchFlags::MOVE_SELF
            | WatchFlags::ONLYDIR;
        let inotify = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
        let mut names: HashMap<i32, Option<BTreeSet<OsString>>> = HashMap::new();
        for dir in dirs {
            let mut awaited = None;
            for dir in dir.ancestors() {
                let watch = inotify::add_watch(&inotify, dir, kinds);
                if let Err(err @ (Errno::NOSPC | Errno::NOMEM)) = watch {
                    return Err(err);
                }
                if let Ok(watch) = watch {
                    let names = names.entry(watch).or_insert_with(|| Some(BTreeSet::new()));
                    match (awaited, &mut *names) {
                        (Some(name), Some(names)) => {
                            names.insert(name);
                        }
                        (Some(_), None) => {}
                        (None, all) => *all = None,
                    }
                    break;
                }
                awaited = dir.file_name().map(OsString::from);
            }
        }
        Ok(Watched { inotify, names })
    }

    /// Read all that has happened, and whether any of it matters.
    fn has_news(&self) -> Result<bool, Errno> {
        let mut buffer = [MaybeUninit::uninit(); 4096];
        let mut events = inotify::Reader::new(self.inotify.as_fd(), &mut buffer);
        let mut has_news = false;
        loop {
            match events.next() {
                Ok(event) => {
                    // Without a name it is of the dir itself, or there was too much to tell.
                    has_news |= event
                        .file_name()
                        .is_none_or(|name| self.matters(event.wd(), name))
                        && !event.events().contains(ReadFlags::IGNORED);
                }
                Err(Errno::AGAIN) => return Ok(has_news),
                Err(Errno::INTR) => {}
                Err(err) => return Err(err),
            }
        }
    }

    fn matters(&self, watch: i32, name: &CStr) -> bool {
        let name = std::ffi::OsStr::from_bytes(name.to_bytes());
        match self.names.get(&watch) {
            Some(Some(names)) => names.contains(name),
            Some(None) => true,
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{RecvTimeoutError, channel};

    use super::*;

    // Mutation checks: watch only what is there; count every name in a dir above; look once
    // after some news; go on for ever.
    #[test]
    fn a_dir_that_comes_later_is_watched_and_what_is_beside_it_is_not() {
        let home = tempfile::tempdir().expect("a dir");
        let at = |path: &str| home.path().join(path);
        let make = |path: &str| std::fs::create_dir_all(at(path)).expect("a dir");
        make("there");
        let dirs = BTreeSet::from([at("there"), at("share/themes")]);
        let (heard, news) = channel();
        let pauses = [100, 1000].map(Duration::from_millis);
        std::thread::spawn(move || {
            watch(|| Watched::new(&dirs), &pauses, || heard.send(()).is_ok())
        });
        let hears = |within: u64| news.recv_timeout(Duration::from_millis(within));
        let (quiet, soon) = (1500, 10_000);
        let rests = || assert_eq!(hears(quiet), Err(RecvTimeoutError::Timeout));
        // It may not have begun to watch yet.
        rests();
        make("beside");
        rests();
        for news in ["share", "share/themes", "share/themes/Arc", "there/Arc"] {
            make(news);
            for _ in pauses {
                assert_eq!(hears(soon), Ok(()), "{news}");
            }
            rests();
        }
    }

    // Mutation checks: end where it cannot be watched anew; keep quiet of the news then.
    #[test]
    fn news_is_told_though_nothing_more_can_be_watched() {
        let home = tempfile::tempdir().expect("a dir");
        let dirs = BTreeSet::from([home.path().to_owned()]);
        let (heard, news) = channel();
        let (begun, begins) = channel();
        std::thread::spawn(move || {
            let is_first = std::cell::Cell::new(true);
            let start = || match is_first.replace(false) {
                true => Watched::new(&dirs).inspect(|_| begun.send(()).expect("it is waited for")),
                false => Err(Errno::MFILE),
            };
            watch(start, &[Duration::from_millis(50)], || {
                heard.send(()).is_ok()
            })
        });
        let soon = Duration::from_secs(10);
        begins.recv_timeout(soon).expect("it is watched");
        for name in ["Arc", "Old"] {
            std::fs::create_dir(home.path().join(name)).expect("a dir");
            assert_eq!(news.recv_timeout(soon), Ok(()), "{name}");
        }
    }
}
