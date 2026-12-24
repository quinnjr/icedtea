//! The few ways in which the daemon's futures wait for each other.

use std::cell::Cell;
use std::future::Future;
use std::time::Duration;

use async_io::Timer;
use event_listener::Event;
use futures_util::FutureExt as _;

/// Whichever is done first. The other is dropped.
///
/// Neither this nor [`within`] is an `async fn`: that would hold what it is
/// given twice, and one in another makes it four times, and so on.
pub fn or<T>(a: impl Future<Output = T>, b: impl Future<Output = T>) -> impl Future<Output = T> {
    futures_lite::future::or(a, b)
}

/// `None` if it takes longer than `limit`.
pub fn within<T>(
    limit: Duration,
    work: impl Future<Output = T>,
) -> impl Future<Output = Option<T>> {
    or(work.map(Some), Timer::after(limit).map(|_| None))
}

/// Something that was raised, once or more, and is to be seen to once.
#[derive(Default)]
pub struct Flag {
    up: Cell<bool>,
    event: Event,
}

impl Flag {
    pub fn raise(&self) {
        self.up.set(true);
        self.event.notify(usize::MAX);
    }

    /// Wait until it is up, and take it down.
    pub async fn taken(&self) {
        while !self.up.replace(false) {
            // One thread: nothing can raise it between the look and this.
            self.event.listen().await;
        }
    }
}

/// The pause after one more failure, given the one before it.
pub fn next_pause(last: Duration, longest: Duration) -> Duration {
    (last * 2).clamp(Duration::from_secs(1), longest)
}
