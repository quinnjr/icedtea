//! Time, threads and the processes of lockers. The model of `flow/model.rs` has its own, so
//! that it can go through what may happen in every order.

use std::io;
use std::process::Command;
use std::time::{Duration, Instant};

use crate::flow::LockerChild;

#[cfg(test)]
pub(crate) trait World {
    fn now(&self) -> Instant;
    fn sleep(&self, duration: Duration);
    fn start(&self, work: Box<dyn FnOnce()>);
    fn spawn_locker(&self) -> Box<dyn LockerChild + Send>;
}

#[cfg(test)]
thread_local! {
    /// The one of this thread, if it is not the real one.
    pub(crate) static OTHER: std::cell::RefCell<Option<std::rc::Rc<dyn World>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn other() -> Option<std::rc::Rc<dyn World>> {
    OTHER.with_borrow(Clone::clone)
}

pub(crate) fn now() -> Instant {
    #[cfg(test)]
    if let Some(other) = other() {
        return other.now();
    }
    Instant::now()
}

pub(crate) fn sleep(duration: Duration) {
    #[cfg(test)]
    if let Some(other) = other() {
        return other.sleep(duration);
    }
    std::thread::sleep(duration);
}

/// Have a thread do this.
pub(crate) fn start(
    thread: std::thread::Builder,
    work: impl FnOnce() + Send + 'static,
) -> io::Result<()> {
    #[cfg(test)]
    if let Some(other) = other() {
        other.start(Box::new(work));
        return Ok(());
    }
    thread.spawn(work).map(drop)
}

pub(crate) fn spawn_locker(command: &mut Command) -> io::Result<Box<dyn LockerChild + Send>> {
    #[cfg(test)]
    if let Some(other) = other() {
        return Ok(other.spawn_locker());
    }
    Ok(Box::new(command.spawn()?))
}
