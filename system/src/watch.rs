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

    /// What comes and goes in the nearest directory that there is above each path.
    pub fn above<'a>(paths: impl IntoIterator<Item = &'a Path>) -> Self {
        let watch = || {
            let fd = Self::open()?;
            let what = WatchFlags::CREATE
                | WatchFlags::MOVED_TO
                | WatchFlags::DELETE_SELF
                | WatchFlags::MOVE_SELF
                | WatchFlags::ONLYDIR;
            for path in paths {
                path.ancestors()
                    .skip(1)
                    .find(|dir| inotify::add_watch(&fd, *dir, what).is_ok())?;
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
