//! D-Bus for threads that wait.
//!
//! zbus is asynchronous only, and runs all connections that a thread makes on that thread, or on
//! one that they share. Most of what the desktop does with a bus is to ask and wait, on a thread
//! that is there for it, and a service may do so while it answers a call itself. So here
//! [every connection](build) has a thread of its own, whatever others do, and
//! [waiting](block_on) takes no part in driving any.

mod blocking;

use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::Thread;

pub use blocking::{Connection, MessageIterator, Proxy, connect};
use zbus::DBusError as _;
use zbus::connection::Builder;
use zbus::names::ErrorName;

/// Wakes the thread that waits in [`block_on`].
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
/// answered, as long as what it waits for is not on the very connection that waits.
///
/// A connection that `work` makes other than with [`build`] shares a thread with others.
pub fn block_on<T>(work: impl Future<Output = T>) -> T {
    let unpark = Arc::new(Unpark {
        thread: std::thread::current(),
        is_woken: AtomicBool::new(false),
    });
    let waker = Waker::from(Arc::clone(&unpark));
    let mut cx = Context::from_waker(&waker);
    let mut work = pin!(work);
    loop {
        if let Poll::Ready(done) = work.as_mut().poll(&mut cx) {
            return done;
        }
        while !unpark.is_woken.swap(false, Ordering::Acquire) {
            std::thread::park();
        }
    }
}

/// Connect as `builder` says. The connection has a thread of its own, which goes with it.
/// Nothing is left of one that nobody waits for any more.
///
/// # Errors
///
/// When there is no such bus, or no thread.
pub async fn build(builder: Builder<'static>) -> zbus::Result<zbus::Connection> {
    let (done, built) = async_channel::bounded(1);
    // What is built inside `zbus::block_on` runs on the runtime of that thread, which zbus gives a
    // new thread once this one is over.
    std::thread::Builder::new()
        .name("icedtea-bus-connect".to_string())
        .spawn(move || {
            zbus::block_on(async {
                let mut given_up = pin!(done.closed());
                let mut work = pin!(builder.build());
                let conn = std::future::poll_fn(|cx| {
                    if given_up.as_mut().poll(cx).is_ready() {
                        return Poll::Ready(None);
                    }
                    work.as_mut().poll(cx).map(Some)
                });
                if let Some(conn) = conn.await {
                    let _ = done.try_send(conn);
                }
            });
        })?;
    let failed = |_| zbus::Error::Failure("the connection was given up".to_string());
    built.recv().await.map_err(failed)?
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
