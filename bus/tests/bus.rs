//! Connections straight from one end to the other, without a bus.

use std::io::{ErrorKind, Read as _};
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use icedtea_bus::{Connection, MessageIterator, answered, block_on, connect};
use zbus::connection::Builder;
use zbus::object_server::Interface;

const LONG: Duration = Duration::from_secs(10);
const SHORT: Duration = Duration::from_millis(200);
const PATH: &str = "/org/icedtea/Test";
const IFACE: &str = "org.icedtea.Test";

/// Who serves `iface`, for whom a call may take [`SHORT`], and who calls it.
fn pair(iface: impl Interface) -> (Connection, Connection) {
    let (ours, theirs) = UnixStream::pair().expect("a pair");
    let server = Builder::unix_stream(ours).server(zbus::Guid::generate());
    let server = server.p2p().method_timeout(SHORT).serve_at(PATH, iface);
    let server = std::thread::spawn(|| connect(server).expect("a server"));
    let client = Builder::unix_stream(theirs).p2p().method_timeout(LONG);
    let client = connect(client).expect("a client");
    (server.join().expect("a server"), client)
}

fn ask(conn: &Connection, member: &str) -> zbus::Result<u32> {
    let reply = conn.call_method(None::<&str>, PATH, Some(IFACE), member, &())?;
    reply.body().deserialize()
}

fn is_late(answer: zbus::Result<u32>) -> bool {
    matches!(answer, Err(zbus::Error::InputOutput(err)) if err.kind() == ErrorKind::TimedOut)
}

struct Answers;

#[zbus::interface(name = "org.icedtea.Test")]
impl Answers {
    fn number(&self) -> u32 {
        7
    }

    /// Asks someone else first, on a connection that it makes for that.
    fn passed_on(&self) -> zbus::fdo::Result<u32> {
        let (_server, client) = pair(Answers);
        Ok(ask(&client, "Number")?)
    }

    /// Asks whoever asks, who cannot be heard until this is over. Returns whether it was given up.
    fn asks_back(&self, #[zbus(connection)] conn: &zbus::Connection) -> bool {
        is_late(ask(&Connection::from(conn.clone()), "Number"))
    }

    fn refused(&self) -> zbus::fdo::Result<u32> {
        Err(zbus::fdo::Error::AccessDenied("not you".to_string()))
    }
}

/// Holds up whatever runs it.
struct Hangs(mpsc::Sender<()>, std::sync::Mutex<mpsc::Receiver<()>>);

#[zbus::interface(name = "org.icedtea.Test")]
impl Hangs {
    fn number(&self) -> u32 {
        self.0.send(()).expect("somebody waits");
        let _ = self.1.lock().expect("not poisoned").recv();
        8
    }
}

/// zbus itself does not let anyone wait while a call is answered.
// Mutation check: have `block_on` be that of zbus.
#[test]
fn who_answers_a_call_may_ask_someone_else_and_wait() {
    let (_server, client) = pair(Answers);
    assert_eq!(ask(&client, "PassedOn").expect("an answer"), 7);
}

/// Made one after the other by the same thread, which would have them share one.
// Mutation check: build it without a thread of its own.
#[test]
fn a_connection_that_is_held_up_holds_up_no_other() {
    let (asked, is_asked) = mpsc::channel();
    let (go, waits) = mpsc::channel();
    let (_hangs, client) = pair(Hangs(asked, waits.into()));
    let slow = std::thread::spawn(move || ask(&client, "Number"));
    is_asked.recv_timeout(LONG).expect("it is asked");
    let (_server, client) = pair(Answers);
    assert_eq!(ask(&client, "Number").expect("an answer"), 7);
    go.send(()).expect("it waits");
    let slow = slow.join().expect("no panic");
    assert_eq!(slow.expect("an answer"), 8);
}

/// Who answers holds up the connection, and what is asked over it in the meantime takes no longer
/// for that than it may.
// Mutation check: leave the limit to zbus.
#[test]
fn a_call_has_its_limit_while_another_is_answered() {
    let (asked, is_asked) = mpsc::channel();
    let (go, waits) = mpsc::channel();
    let (server, client) = pair(Hangs(asked, waits.into()));
    let slow = std::thread::spawn(move || ask(&client, "Number"));
    is_asked.recv_timeout(LONG).expect("it is asked");
    let (tell, told) = mpsc::channel();
    std::thread::spawn(move || {
        let started = Instant::now();
        let late = is_late(ask(&server, "Number"));
        let _ = tell.send((late, started.elapsed()));
    });
    let given_up = told.recv_timeout(LONG / 2);
    go.send(()).expect("it waits");
    let (late, took) = given_up.expect("it is given up");
    assert!(late);
    assert!(took >= SHORT, "{took:?}");
    let slow = slow.join().expect("no panic");
    assert_eq!(slow.expect("an answer"), 8);
}

// Mutation check: leave the limit to zbus.
#[test]
fn who_asks_back_while_it_answers_is_not_held_up_for_ever() {
    let (_server, client) = pair(Answers);
    let reply = client.call_method(None::<&str>, PATH, Some(IFACE), "AsksBack", &());
    let reply = reply.expect("an answer");
    assert!(reply.body().deserialize::<bool>().expect("a bool"));
}

/// The other end never says anything, and sees ours go.
// Mutation check: do not look whether anybody still waits.
#[test]
fn nothing_is_left_of_a_connection_that_is_given_up() {
    let (ours, mut theirs) = UnixStream::pair().expect("a pair");
    let builder = Builder::unix_stream(ours).p2p();
    let mut work = Box::pin(icedtea_bus::build(builder));
    let begun = block_on(std::future::poll_fn(|cx| {
        std::task::Poll::Ready(work.as_mut().poll(cx).is_pending())
    }));
    assert!(begun);
    let mut said = [0];
    theirs.set_read_timeout(Some(LONG)).expect("a limit");
    theirs.read_exact(&mut said).expect("it greets us");
    drop(work);
    theirs.read_to_end(&mut Vec::new()).expect("it hangs up");
}

/// What the end of a connection is to those who have it.
#[test]
fn a_connection_that_ends_is_known_to_have() {
    let (server, client) = pair(Answers);
    let messages = MessageIterator::from(&client);
    let heard = std::thread::spawn(move || messages.map_while(Result::ok).count());
    assert!(!client.is_closed());
    server.close().expect("hang up");
    client.closed();
    assert!(client.is_closed());
    assert!(ask(&client, "Number").is_err_and(|err| answered(&err).is_none()));
    assert_eq!(heard.join().expect("no panic"), 0);
}

/// Whether zbus knows the name of the error or not, it is told from having had no answer.
// Mutation check: leave out either kind.
#[test]
fn an_error_that_is_an_answer_is_told_by_its_name() {
    let (_server, client) = pair(Answers);
    let refused = ask(&client, "Refused").expect_err("it refuses");
    let (name, why) = answered(&refused).expect("an answer");
    let denied = "org.freedesktop.DBus.Error.AccessDenied";
    assert_eq!((name.as_str(), why), (denied, Some("not you")));

    let call = zbus::Message::method_call(PATH, "Number").sender(":1.1");
    let call = call.build(&()).expect("a message");
    let error = |name| zbus::Message::error(&call.header(), name).build(&());
    for name in ["org.icedtea.Error.Test", denied] {
        let err = zbus::Error::from(error(name).expect("a message"));
        let (said, why) = answered(&err).expect("an answer");
        assert_eq!((said.as_str(), why), (name, None));
    }
    assert!(answered(&zbus::Error::NameTaken).is_none());
}

/// Work that wakes itself with every poll never lets the thread park.
// Mutation check: look at the clock only before parking.
#[test]
fn the_limit_holds_for_work_that_keeps_waking_itself() {
    let end = Instant::now() + Duration::from_secs(20);
    let restless = std::future::poll_fn(|cx| {
        if Instant::now() >= end {
            return std::task::Poll::Ready(());
        }
        cx.waker().wake_by_ref();
        std::task::Poll::Pending
    });
    assert_eq!(
        icedtea_bus::within(Duration::from_millis(50), restless),
        None
    );
}
