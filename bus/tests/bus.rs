//! Connections straight from one end to the other, without a bus.

use std::io::Read as _;
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use icedtea_bus::{Connection, MessageIterator, answered, block_on, connect};
use zbus::connection::Builder;
use zbus::object_server::Interface;

const LONG: Duration = Duration::from_secs(10);
const PATH: &str = "/org/icedtea/Test";
const IFACE: &str = "org.icedtea.Test";

/// Who serves `iface`, and who calls it.
fn pair(iface: impl Interface) -> (Connection, Connection) {
    let (ours, theirs) = UnixStream::pair().expect("a pair");
    let server = Builder::unix_stream(ours).server(zbus::Guid::generate());
    let server = server.p2p().serve_at(PATH, iface);
    let server = std::thread::spawn(|| connect(server).expect("a server"));
    let client = Builder::unix_stream(theirs).p2p().method_timeout(LONG);
    let client = connect(client).expect("a client");
    (server.join().expect("a server"), client)
}

fn ask(conn: &Connection, member: &str) -> zbus::Result<u32> {
    let reply = conn.call_method(None::<&str>, PATH, Some(IFACE), member, &())?;
    reply.body().deserialize()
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

/// How many threads there are, and how often they have gone to sleep.
fn threads() -> (usize, u64) {
    let tasks = std::fs::read_dir("/proc/self/task").expect("our threads");
    let sleeps = tasks.filter_map(|task| {
        // It may have ended.
        let status = std::fs::read_to_string(task.ok()?.path().join("status")).ok()?;
        let sleeps = status
            .lines()
            .find_map(|line| line.strip_prefix("voluntary_ctxt_switches:"));
        sleeps?.trim().parse::<u64>().ok()
    });
    sleeps.fold((0, 0), |(count, sum), sleeps| (count + 1, sum + sleeps))
}

fn wait_for_threads(count: usize) {
    let started = Instant::now();
    while threads().0 != count {
        assert!(
            started.elapsed() < LONG,
            "{} threads, not {count}",
            threads().0
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// One thread for each, which sleeps while there is nothing to do and goes with it.
// Only one test may run in the process, as with nextest.
#[test]
fn an_idle_connection_costs_one_thread_that_sleeps() {
    if std::env::var_os("NEXTEST").is_none() {
        return;
    }
    let before = threads().0;
    let (server, client) = pair(Answers);
    assert_eq!(ask(&client, "Number").expect("an answer"), 7);
    wait_for_threads(before + 2);
    std::thread::sleep(Duration::from_millis(200));
    let (_, slept) = threads();
    std::thread::sleep(Duration::from_secs(1));
    let (_, sleeps) = threads();
    assert!(sleeps - slept <= 2, "woke {} times", sleeps - slept);
    drop((server, client));
    wait_for_threads(before);
}
