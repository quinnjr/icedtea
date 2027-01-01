//! D-Bus for threads that wait.
//!
//! zbus is asynchronous only, and runs all connections that a thread makes on that thread, or on
//! one that they share. Most of what the desktop does with a bus is to ask and wait, on a thread
//! that is there for it, and a service may do so while it answers a call itself. So here
//! [waiting](block_on) takes no part in driving any connection. One that [serves](build) has a
//! thread of its own, as whatever answers its calls may take its time. Those that
//! [only ask](build_shared) run nothing of ours there, and have one between them all: each of these
//! threads needs four descriptors besides the sockets.

mod blocking;

use std::any::Any;
use std::cell::Cell;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::Thread;
use std::time::{Duration, Instant};

use async_channel::{Receiver, Sender};
pub use blocking::{Connection, MessageIterator, Proxy, connect, connect_shared};
use zbus::DBusError as _;
use zbus::connection::Builder;
use zbus::export::futures_core::Stream as _;
use zbus::names::ErrorName;

thread_local! {
    /// Whether this is the thread of [`build_shared`].
    static IS_SHARED: Cell<bool> = const { Cell::new(false) };
}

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
/// A connection that `work` makes other than with [`build`] or [`build_shared`] shares a thread with
/// who knows what.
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
    debug_assert!(
        !IS_SHARED.get(),
        "this holds up all connections that only ask; one that serves needs `build`"
    );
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

/// What comes of `work`, which may wait, on a thread of its own. For a method that is `async`: all
/// calls to a connection are answered by one thread, and one that waits there holds up the others.
///
/// `None` if there is no thread for it, or if it panics.
pub async fn aside<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (done, result) = async_channel::bounded(1);
    let thread = std::thread::Builder::new().name("icedtea-bus-aside".to_string());
    let work = move || {
        let _ = done.try_send(work());
    };
    thread.spawn(work).ok()?;
    result.recv().await.ok()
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
            let connect = unless_given_up(&done, builder);
            let built = catch_unwind(AssertUnwindSafe(|| zbus::block_on(connect)));
            let built = built.unwrap_or_else(|panic| Some(Err(panicked(&*panic))));
            if let Some(built) = built {
                let _ = done.try_send(built);
            }
        })?;
    built.recv().await.map_err(unsaid)?
}

/// Connect as `builder` says, for a connection that only asks and listens. All of these have one
/// thread between them, which stays.
///
/// One that serves needs [`build`]: what answers a call would run on that thread, and hold up all
/// others, for ever if it waits for one of them.
///
/// # Errors
///
/// As [`build`].
pub async fn build_shared(builder: Builder<'static>) -> zbus::Result<zbus::Connection> {
    let (done, built) = async_channel::bounded(1);
    share(Wanted { builder, done })?;
    built.recv().await.map_err(unsaid)?
}

/// A connection that somebody waits for.
struct Wanted {
    builder: Builder<'static>,
    done: Sender<zbus::Result<zbus::Connection>>,
}

/// Have the thread of those that only ask connect, which is started if there is none.
fn share(wanted: Wanted) -> std::io::Result<()> {
    static THREAD: Mutex<Option<Sender<Wanted>>> = Mutex::new(None);

    let mut thread = THREAD.lock().unwrap_or_else(PoisonError::into_inner);
    let wanted = match &*thread {
        Some(wants) => match wants.try_send(wanted) {
            Ok(()) => return Ok(()),
            // It is gone, which takes a panic of the runtime.
            Err(unsent) => unsent.into_inner(),
        },
        None => wanted,
    };
    let (wants, wanting) = async_channel::unbounded();
    let _ = wants.try_send(wanted);
    std::thread::Builder::new()
        .name("icedtea-bus".to_string())
        .spawn(move || {
            IS_SHARED.set(true);
            zbus::block_on(connect_all(wanting));
        })?;
    *thread = Some(wants);
    Ok(())
}

/// Connect whoever wants it, all at once: a bus that says nothing holds up nobody else. Never ends,
/// so that `zbus::block_on` keeps driving what was connected.
async fn connect_all(wanting: Receiver<Wanted>) {
    let mut wanting = pin!(wanting);
    let mut connecting: Vec<Pin<Box<dyn Future<Output = ()> + Send>>> = Vec::new();
    std::future::poll_fn(|cx| {
        while let Poll::Ready(Some(wanted)) = wanting.as_mut().poll_next(cx) {
            connecting.push(Box::pin(connect_one(wanted)));
        }
        connecting.retain_mut(|one| one.as_mut().poll(cx).is_pending());
        Poll::Pending
    })
    .await
}

async fn connect_one(Wanted { builder, done }: Wanted) {
    let mut work = pin!(unless_given_up(&done, builder));
    let built = std::future::poll_fn(|cx| {
        catch_unwind(AssertUnwindSafe(|| work.as_mut().poll(cx)))
            .unwrap_or_else(|panic| Poll::Ready(Some(Err(panicked(&*panic)))))
    })
    .await;
    if let Some(built) = built {
        let _ = done.try_send(built);
    }
}

/// What `builder` builds, or none once nobody waits for it at the other end of `done`.
async fn unless_given_up<T>(
    done: &Sender<T>,
    builder: Builder<'static>,
) -> Option<zbus::Result<zbus::Connection>> {
    let mut given_up = pin!(done.closed());
    let mut work = pin!(builder.build());
    std::future::poll_fn(|cx| {
        if given_up.as_mut().poll(cx).is_ready() {
            return Poll::Ready(None);
        }
        work.as_mut().poll(cx).map(Some)
    })
    .await
}

fn unsaid(_: async_channel::RecvError) -> zbus::Error {
    zbus::Error::Failure("the thread that connects is gone".to_string())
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
