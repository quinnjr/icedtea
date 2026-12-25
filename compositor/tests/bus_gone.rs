//! The bus drops the compositor. It must not end for that, as every window would go with it.

#[path = "support/binary.rs"]
mod binary;
#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::os::unix::fs::MetadataExt as _;
use std::time::{Duration, Instant};

use binary::{Killed, command, wait_for};
use icedtea_contract::{COMPOSITOR_BUS_NAME, COMPOSITOR_IFACE, COMPOSITOR_PATH};
use icedtea_harness::{SessionLockClient, runtime_dir};
use zbus::blocking::connection::Builder;
use zbus::blocking::{Connection, MessageIterator};

fn connect(address: &str) -> Connection {
    Builder::address(address)
        .and_then(Builder::build)
        .expect("a connection")
}

fn call(conn: &Connection, member: &str) -> Option<zbus::Message> {
    let name = Some(COMPOSITOR_BUS_NAME);
    conn.call_method(name, COMPOSITOR_PATH, Some(COMPOSITOR_IFACE), member, &())
        .ok()
}

// Mutation checks: do not serve again; do so only once; wait longer each time; go on sending the signals on the old connection; make
// another socket for lockers, which one that runs does not know.
#[test]
fn a_compositor_that_the_bus_dropped_is_on_the_next_bus() {
    let dir = tempfile::tempdir().expect("a directory");
    let socket = dir.path().join("bus");
    let Some(bus) = private_bus::spawn_at(&socket) else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    let spawned = command(runtime_dir(), "headless", &bus.address).spawn();
    let mut compositor = Killed(spawned.expect("spawn the compositor"));
    let conn = connect(&bus.address);
    let said = |conn: &Connection, member: &str| -> String {
        let answer = wait_for("the compositor to serve", || call(conn, member));
        answer.body().deserialize().expect("a string")
    };
    let display = said(&conn, "WaylandDisplay");
    let lockers = said(&conn, "LockerDisplay");
    let file = || std::fs::metadata(&lockers).expect("the socket").ino();
    let before = file();
    drop(bus);
    let bus = private_bus::spawn_at(&socket).expect("the next bus");
    assert_eq!(said(&connect(&bus.address), "WaylandDisplay"), display);
    drop(bus);
    // It tries in vain a few times.
    std::thread::sleep(Duration::from_secs(4));

    let bus = private_bus::spawn_at(&socket).expect("the bus after that");
    let conn = connect(&bus.address);
    let start = Instant::now();
    assert_eq!(said(&conn, "WaylandDisplay"), display);
    let waited = start.elapsed();
    assert!(waited < Duration::from_secs(2), "{waited:?}");
    assert_eq!(said(&conn, "LockerDisplay"), lockers);
    assert_eq!(file(), before, "it is the one there was");
    assert!(compositor.0.try_wait().expect("its state").is_none());
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(COMPOSITOR_IFACE)
        .and_then(|rule| rule.member("SessionLockChanged"))
        .expect("a rule")
        .build();
    let mut signals = MessageIterator::for_match_rule(rule, &conn, None).expect("subscribe");
    let mut locker = SessionLockClient::spawn(&lockers);
    locker.lock();
    let (_, is_locked): (u64, bool) = signals
        .next()
        .expect("a signal")
        .expect("a message")
        .body()
        .deserialize()
        .expect("its body");
    assert!(is_locked);
}

// Mutation check: look for something every so often.
#[test]
fn a_compositor_with_no_event_to_send_sleeps() {
    let dir = tempfile::tempdir().expect("a directory");
    let Some((compositor, _bus, address)) = binary::compositor(dir.path(), "headless") else {
        return;
    };
    let conn = connect(&address);
    wait_for("the compositor to serve", || call(&conn, "WaylandDisplay"));
    let sleeps = || -> u32 {
        let tasks = std::fs::read_dir(format!("/proc/{}/task", compositor.0.id()));
        let mut found = tasks.expect("its threads").filter_map(|task| {
            let status = std::fs::read_to_string(task.ok()?.path().join("status")).ok()?;
            let of = |key: &str| status.lines().find_map(|line| line.strip_prefix(key));
            let sleeps = of("voluntary_ctxt_switches:")?.trim().parse().ok()?;
            (of("Name:")?.trim() == "icedtea-emitter").then_some(sleeps)
        });
        found.next().expect("the thread that sends the events")
    };
    std::thread::sleep(Duration::from_secs(1));
    let before = sleeps();
    std::thread::sleep(Duration::from_secs(2));
    let woke = sleeps() - before;
    assert!(woke <= 1, "{woke} times");
}
