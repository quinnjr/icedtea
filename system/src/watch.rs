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
    /// it. The runtime directory is that of many, so `other` is watched by itself while
    /// it is there.
    pub fn of(path: &Path, other: Option<&Path>) -> Self {
        let watch = || {
            let fd = Self::open()?;
            let end = WatchFlags::ATTRIB | WatchFlags::DELETE_SELF | WatchFlags::MOVE_SELF;
            let what = WatchFlags::CREATE
                | WatchFlags::MOVED_TO
                | WatchFlags::DELETE_SELF
                | WatchFlags::MOVE_SELF
                | WatchFlags::ONLYDIR;
            let above = |path: &Path| {
                let mut dirs = path.ancestors().skip(1);
                dirs.any(|dir| inotify::add_watch(&fd, dir, what).is_ok())
            };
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

    /// Whether it tells anything at all.
    pub fn works(&self) -> bool {
        self.0.is_some()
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
