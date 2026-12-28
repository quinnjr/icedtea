//! Files that tell when something happens to them, by inotify.

use std::os::fd::OwnedFd;
use std::path::Path;

use async_io::Async;
use rustix::fs::inotify::{self, CreateFlags, WatchFlags};

/// What is watched, or nothing if it can't be: then nothing is told either.
pub struct Watch(Option<Async<OwnedFd>>);

impl Watch {
    fn open() -> Option<OwnedFd> {
        inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).ok()
    }

    /// Whether anything new comes to be at `path`, and the end or the coming of
    /// `other`. For a path all is told that comes to the nearest directory there is above
    /// it, and for a link also what comes to where that leads. The runtime directory is
    /// that of many, so `other` is watched by itself while it is there.
    pub fn of(path: &Path, other: Option<&Path>) -> Self {
        let watch = || {
            let fd = Self::open()?;
            let end = WatchFlags::ATTRIB | WatchFlags::DELETE_SELF | WatchFlags::MOVE_SELF;
            let what = WatchFlags::CREATE
                | WatchFlags::MOVED_TO
                | WatchFlags::DELETE_SELF
                | WatchFlags::MOVE_SELF
                | WatchFlags::ONLYDIR;
            let add = |dir: &Path| inotify::add_watch(&fd, dir, what).is_ok();
            let above = |path: &Path| all_above(path, add);
            let is_watched = above(path)
                && other.is_none_or(|it| inotify::add_watch(&fd, it, end).is_ok() || above(it));
            if !is_watched {
                return None;
            }
            Async::new(fd).ok()
        };
        Watch(watch())
    }

    /// What is written to this file. For one in sysfs the kernel says so, too.
    pub fn written(path: &Path) -> Self {
        let watch = || {
            let fd = Self::open()?;
            inotify::add_watch(&fd, path, WatchFlags::MODIFY).ok()?;
            Async::new(fd).ok()
        };
        Watch(watch())
    }

    pub async fn change(&self) {
        let Some(fd) = &self.0 else {
            return std::future::pending().await;
        };
        if fd.readable().await.is_err() {
            return std::future::pending().await;
        }
        // What it was doesn't matter: whoever waits looks for itself.
        let mut events = [0u8; 4096];
        while rustix::io::read(fd.get_ref(), &mut events[..]).is_ok_and(|read| read > 0) {}
    }
}

/// Watch the directory of `path` by `add`, and that of each path that it leads to as a
/// link. Whether all of them are.
fn all_above(path: &Path, mut add: impl FnMut(&Path) -> bool) -> bool {
    let mut path = path.to_owned();
    // The kernel follows no more either.
    for _ in 0..40 {
        if !nearest_above(&path, &mut add) {
            return false;
        }
        let Ok(to) = std::fs::read_link(&path) else {
            return true;
        };
        path = path.parent().unwrap_or(&path).join(to);
    }
    true
}

/// Watch the nearest directory that there is above `path`.
fn nearest_above(path: &Path, add: &mut impl FnMut(&Path) -> bool) -> bool {
    let dirs: Vec<&Path> = path.ancestors().skip(1).collect();
    let Some(there) = dirs.iter().position(|dir| add(dir)) else {
        return false;
    };
    // The next one may have been made before this one was watched.
    let _ = dirs[..there].iter().rev().all(|dir| add(dir));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mutation check: don't look at those below once more, or only at the next one.
    #[test]
    fn a_directory_that_is_made_in_between_is_watched() {
        let mut asked = Vec::new();
        // Nothing but `/run` is there, until that is watched.
        let mut is_made = false;
        let watched = nearest_above(Path::new("/run/a/b/c/native"), &mut |dir| {
            asked.push(dir.to_owned());
            is_made |= dir == Path::new("/run");
            is_made && dir != Path::new("/run/a/b/c")
        });
        assert!(watched);
        let all = ["/run/a/b/c", "/run/a/b", "/run/a", "/run"];
        let again = ["/run/a", "/run/a/b", "/run/a/b/c"];
        let wanted: Vec<_> = all.iter().chain(&again).map(Path::new).collect();
        assert_eq!(asked, wanted);
    }

    /// Mutation check: go on for ever.
    #[test]
    fn links_in_a_circle_have_an_end() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink("link", &link).unwrap();
        assert!(all_above(&link, |_| true));
    }
}
