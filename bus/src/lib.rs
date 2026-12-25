//! D-Bus for threads that wait.
//!
//! zbus is asynchronous only, and runs all connections that a thread makes on that thread, or on
//! one that they share. Most of what the desktop does with a bus is to ask and wait, on a thread
//! that is there for it, and a service may do so while it answers a call itself. So here
//! [every connection](build) has a thread of its own, whatever others do, and
//! [waiting](block_on) takes no part in driving any.

mod blocking;

use std::any::Any;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::Thread;
use std::time::{Duration, Instant};

pub use blocking::{Connection, MessageIterator, Proxy, connect};
use zbus::DBusError as _;
use zbus::connection::Builder;
use zbus::names::ErrorName;

/// Wakes the thread that waits in [`wait`].
struct Unpark {
    thread: Thread,
    /// A thread may be unparked by anyone, and `work` may park it itself.
    is_woken: AtomicBool,
}

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if !self.is_woken.swap(true, Ordering::Release) {
            self.thread.unpark();
        }
    }
}

/// Wait for `work`. Unlike `zbus::block_on`, this may be done anywhere, also while a call is
/// answered.
///
/// What waits for an answer over the connection that the call came over never gets one, as it holds
/// up whoever would read it, and no limit of zbus ends that either: they are kept by the same
/// thread. [`Connection::wait`] has one that holds.
///
/// A connection that `work` makes other than with [`build`] shares a thread with others.
pub fn block_on<T>(work: impl Future<Output = T>) -> T {
    match wait(None, work) {
        Some(done) => done,
        None => unreachable!("there is no limit"),
    }
}

/// What comes of `work`, if it does within `limit`. It is this thread that keeps the time, so it
/// does whatever else is held up.
pub fn within<T>(limit: Duration, work: impl Future<Output = T>) -> Option<T> {
    // One that is too far off to tell is none.
    wait(Instant::now().checked_add(limit), work)
}

fn wait<T>(until: Option<Instant>, work: impl Future<Output = T>) -> Option<T> {
    let unpark = Arc::new(Unpark {
        thread: std::thread::current(),
        is_woken: AtomicBool::new(false),
    });
    let waker = Waker::from(Arc::clone(&unpark));
    let mut cx = Context::from_waker(&waker);
    let mut work = pin!(work);
    loop {
        if let Poll::Ready(done) = work.as_mut().poll(&mut cx) {
            return Some(done);
        }
        // Here as well, for work that keeps waking itself never gets to where it parks.
        if until.is_some_and(|until| Instant::now() >= until) {
            return None;
        }
        while !unpark.is_woken.swap(false, Ordering::Acquire) {
            let Some(until) = until else {
                std::thread::park();
                continue;
            };
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            std::thread::park_timeout(left);
        }
    }
}

/// Connect as `builder` says. The connection has a thread of its own, which goes with it.
/// Nothing is left of one that nobody waits for any more.
///
/// # Errors
///
/// When there is no such bus, or no thread. If zbus panics, the error says of what.
pub async fn build(builder: Builder<'static>) -> zbus::Result<zbus::Connection> {
    let (done, built) = async_channel::bounded(1);
    // What is built inside `zbus::block_on` runs on the runtime of that thread. zbus gives it a new
    // thread as `block_on` returns, and panics if there is none to be had: only then is there a
    // connection to hand out.
    std::thread::Builder::new()
        .name("icedtea-bus-connect".to_string())
        .spawn(move || {
            let connect = async {
                let mut given_up = pin!(done.closed());
                let mut work = pin!(builder.build());
                std::future::poll_fn(|cx| {
                    if given_up.as_mut().poll(cx).is_ready() {
                        return Poll::Ready(None);
                    }
                    work.as_mut().poll(cx).map(Some)
                })
                .await
            };
            let built = catch_unwind(AssertUnwindSafe(|| zbus::block_on(connect)));
            let built = built.unwrap_or_else(|panic| Some(Err(panicked(&*panic))));
            if let Some(built) = built {
                let _ = done.try_send(built);
            }
        })?;
    let unsaid = |_| zbus::Error::Failure("the thread that connects is gone".to_string());
    built.recv().await.map_err(unsaid)?
}

/// That zbus panicked while it connected, and what it said.
fn panicked(panic: &(dyn Any + Send)) -> zbus::Error {
    let why = panic.downcast_ref::<String>().map(String::as_str);
    let why = why.or_else(|| panic.downcast_ref::<&str>().copied());
    let why = why.unwrap_or("for no known reason");
    zbus::Error::Failure(format!("zbus panicked while it connected: {why}"))
}

/// The name of the error that `err` is, if it is one that whoever was asked answered with, and
/// what they had to say about it.
#[must_use]
pub fn answered(err: &zbus::Error) -> Option<(ErrorName<'_>, Option<&str>)> {
    match err {
        zbus::Error::MethodError(name, why, _) => Some((name.as_ref(), why.as_deref())),
        // What the names that zbus knows become.
        zbus::Error::FDO(err) => {
            let why = err.description().filter(|why| !why.is_empty());
            Some((err.name(), why))
        }
        _ => None,
    }
}
