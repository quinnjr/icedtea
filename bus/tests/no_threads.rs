//! Without room for another thread. The only test of its process, all of which has none.

use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::pin::Pin;
use std::task::Poll;
use std::time::Duration;

use icedtea_bus::{block_on, build, within};
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use zbus::connection::Builder;

const LONG: Duration = Duration::from_secs(10);

/// The thread that connects is there, and the one that the connection is to have is not.
// Mutation checks: hand it out before zbus has that thread; do not say of what zbus panicked.
#[test]
fn a_connection_that_nobody_would_read_is_not_handed_out() {
    let (ours, mut theirs) = UnixStream::pair().expect("a pair");
    let mut work = Box::pin(build(Builder::unix_stream(ours).p2p()));
    let mut poll = || {
        block_on(std::future::poll_fn(|cx| {
            Poll::Ready(Pin::new(&mut work).poll(cx).is_pending())
        }))
    };
    assert!(poll(), "it takes an answer");
    theirs.set_read_timeout(Some(LONG)).expect("a limit");
    theirs.read_exact(&mut [0]).expect("it greets us");

    let limit = getrlimit(Resource::Nproc);
    let none = Rlimit {
        current: Some(0),
        maximum: limit.maximum,
    };
    setrlimit(Resource::Nproc, none).expect("a limit");
    if std::thread::Builder::new().spawn(|| {}).is_ok() {
        eprintln!("SKIPPED: this user has no limit");
        return;
    }
    let guid = zbus::Guid::generate();
    write!(theirs, "OK {guid}\r\nAGREE_UNIX_FD\r\n").expect("it listens");
    let built = within(LONG, work).expect("it ends");
    setrlimit(Resource::Nproc, limit).expect("no limit");
    let err = built.map(drop).expect_err("there is no thread");
    assert!(err.to_string().contains("thread"), "{err}");
    assert!(err.to_string().contains("panicked"), "{err}");
}
