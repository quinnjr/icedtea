//! What connections that only ask cost together. The only test of its process, whose threads and
//! descriptors it counts.

use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use icedtea_bus::{Connection, build_shared, connect, connect_shared, within};
use zbus::connection::Builder;

const LONG: Duration = Duration::from_secs(10);
const ANSWER: Duration = Duration::from_secs(3);
/// An epoll, a timer and both ends of a pipe.
const RUNTIME: usize = 4;

struct Number;

#[zbus::interface(name = "org.icedtea.Test")]
impl Number {
    fn number(&self) -> u32 {
        7
    }

    /// What only a connection with a thread of its own may do.
    fn wait(&self) -> u32 {
        icedtea_bus::block_on(async { 7 })
    }
}

/// One that asks on the shared thread, and one that answers on its own.
fn pair() -> (Connection, Connection) {
    let (ours, theirs) = UnixStream::pair().expect("a pair");
    let server = Builder::unix_stream(ours).server(zbus::Guid::generate());
    let server = server.p2p().serve_at("/", Number).method_timeout(ANSWER);
    let server = std::thread::spawn(|| connect(server).expect("a server"));
    let client = Builder::unix_stream(theirs).p2p().serve_at("/", Number);
    let client = connect_shared(client.method_timeout(ANSWER)).expect("a client");
    (client, server.join().expect("a server"))
}

fn ask(conn: &Connection, what: &str) -> zbus::Result<u32> {
    let iface = Some("org.icedtea.Test");
    let answer = conn.call_method(None::<&str>, "/", iface, what, &())?;
    answer.body().deserialize()
}

fn count(what: &str) -> usize {
    let there = std::fs::read_dir(format!("/proc/self/{what}")).expect("our own");
    there.count()
}

fn wait_for(threads: usize, descriptors: usize) {
    let started = Instant::now();
    loop {
        let now = (count("task"), count("fd"));
        if now == (threads, descriptors) {
            return;
        }
        assert!(
            started.elapsed() < LONG,
            "{now:?} threads and descriptors, not {threads} and {descriptors}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

// Mutation checks: a thread for each; keep one that was given up; connect one after the other; let
// what answers wait on the shared thread.
#[test]
fn connections_that_only_ask_have_one_thread_between_them() {
    let (threads, descriptors) = (count("task"), count("fd"));
    drop(pair());
    // The shared thread stays.
    let (threads, descriptors) = (threads + 1, descriptors + RUNTIME);
    wait_for(threads, descriptors);

    let pairs: Vec<_> = (0..10).map(|_| pair()).collect();
    for (client, _) in &pairs {
        assert_eq!(ask(client, "Number").expect("an answer"), 7);
    }
    // The server of each has a thread, a runtime, a socket and the process of its client, and the
    // client has a socket.
    wait_for(threads + 10, descriptors + 10 * (RUNTIME + 3));
    drop(pairs);
    wait_for(threads, descriptors);

    // One that says nothing holds up nobody, and is gone when nobody waits for it.
    let mut silent_ends = Vec::new();
    for _ in 0..100 {
        let (ours, theirs) = UnixStream::pair().expect("a pair");
        silent_ends.push(theirs);
        let mut silent = Box::pin(build_shared(Builder::unix_stream(ours).p2p()));
        assert!(within(Duration::from_millis(1), silent.as_mut()).is_none());
        let (client, _server) = pair();
        assert_eq!(ask(&client, "Number").expect("an answer"), 7);
    }
    wait_for(threads, descriptors + silent_ends.len());

    // Who answers may wait, but not there.
    let (client, server) = pair();
    assert_eq!(ask(&client, "Wait").expect("an answer"), 7);
    if cfg!(debug_assertions) {
        assert!(ask(&server, "Wait").is_err());
        drop((client, server));
        let (client, _server) = pair();
        assert_eq!(ask(&client, "Number").expect("an answer"), 7);
    }
}
