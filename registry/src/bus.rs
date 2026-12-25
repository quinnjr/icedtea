//! Connections to a bus that nobody waits on for ever.

use std::future::Future;
use std::io::ErrorKind;
use std::pin::{Pin, pin};
use std::task::Poll;
use std::time::Duration;

use icedtea_bus::Connection;
use zbus::connection::Builder;

/// How long an answer may take where nothing is held up by waiting for it. Whoever holds
/// something up has a limit of their own.
pub const PATIENCE: Duration = Duration::from_secs(10);

/// How long to wait before a bus that is gone is tried again. That costs next to nothing, and
/// until then there is no panel, and nothing that locks.
pub const RECONNECT: Duration = Duration::from_secs(1);

/// How long to wait before the first and, in the end, each further try.
pub const BACKOFF_MIN: Duration = Duration::from_millis(500);
pub const BACKOFF_MAX: Duration = Duration::from_secs(30);

/// How long to wait after this many failures in a row before trying again, for all that
/// locking needs.
#[must_use]
pub fn backoff(failures: u32) -> Duration {
    (BACKOFF_MIN * 2u32.pow(failures.min(6))).min(BACKOFF_MAX)
}

/// Connect as `builder` says, in [`PATIENCE`], with calls that take no longer than `call`.
/// zbus has a limit for the calls only: a bus that accepts and then says nothing would be
/// waited for until it is gone.
///
/// # Errors
///
/// When there is no such bus, or it does not answer in time (see [`is_timeout`]).
pub fn connect(builder: Builder<'static>, call: Duration) -> zbus::Result<Connection> {
    connect_within(builder, call, PATIENCE)
}

fn connect_within(
    builder: Builder<'static>,
    call: Duration,
    limit: Duration,
) -> zbus::Result<Connection> {
    // Dropped if it takes too long, and what there is of a connection with it.
    let built = within(limit, icedtea_bus::build(builder.method_timeout(call)));
    let built = built.unwrap_or_else(|| Err(std::io::Error::from(ErrorKind::TimedOut).into()));
    built.map(Connection::from)
}

/// What comes of `work`, if it does within `limit`.
pub fn within<T>(limit: Duration, work: impl Future<Output = T>) -> Option<T> {
    let mut work = pin!(work);
    let mut timer = async_io::Timer::after(limit);
    icedtea_bus::block_on(std::future::poll_fn(|cx| {
        if let Poll::Ready(done) = work.as_mut().poll(cx) {
            return Poll::Ready(Some(done));
        }
        Pin::new(&mut timer).poll(cx).map(|_| None)
    }))
}

/// Whether there was no answer in time. What was asked for may still be done.
#[must_use]
pub fn is_timeout(err: &zbus::Error) -> bool {
    matches!(err, zbus::Error::InputOutput(err) if err.kind() == ErrorKind::TimedOut)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bus that accepts and says nothing.
    // Mutation check: do not look at the timer.
    #[test]
    fn a_bus_that_hangs_is_not_waited_for_for_ever() {
        let dir = tempfile::tempdir().expect("a directory");
        let path = dir.path().join("bus");
        let _bus = std::os::unix::net::UnixListener::bind(&path).expect("a socket");
        let address = format!("unix:path={}", path.display());
        let (done, is_done) = crossbeam_channel::bounded(1);
        std::thread::spawn(move || {
            let builder = Builder::address(address.as_str());
            let limit = Duration::from_millis(200);
            let connected = connect_within(builder, PATIENCE, limit);
            let _ = done.send(connected.map(|_| ()));
        });
        let connected = is_done.recv_timeout(PATIENCE).expect("it gave up");
        assert!(connected.is_err_and(|err| is_timeout(&err)));
    }
}
