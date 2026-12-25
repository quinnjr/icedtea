//! What a connection costs. The only test of its process, whose threads it counts.

use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use icedtea_bus::{answered, connect};
use zbus::connection::Builder;

const LONG: Duration = Duration::from_secs(10);

struct Empty;

#[zbus::interface(name = "org.icedtea.Test")]
impl Empty {}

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
#[test]
fn an_idle_connection_costs_one_thread_that_sleeps() {
    let before = threads().0;
    let (ours, theirs) = UnixStream::pair().expect("a pair");
    let server = Builder::unix_stream(ours).server(zbus::Guid::generate());
    let server = server.p2p().serve_at("/", Empty);
    let server = std::thread::spawn(|| connect(server).expect("a server"));
    let client = Builder::unix_stream(theirs).p2p().method_timeout(LONG);
    let client = connect(client).expect("a client");
    let server = server.join().expect("a server");
    // It knows no such call, which is an answer.
    let asked = client.call_method(None::<&str>, "/", None::<&str>, "Number", &());
    assert!(asked.is_err_and(|err| answered(&err).is_some()));
    wait_for_threads(before + 2);
    std::thread::sleep(Duration::from_millis(200));
    let (_, slept) = threads();
    std::thread::sleep(Duration::from_secs(1));
    let (_, sleeps) = threads();
    assert!(sleeps - slept <= 2, "woke {} times", sleeps - slept);
    drop((server, client));
    wait_for_threads(before);
}
