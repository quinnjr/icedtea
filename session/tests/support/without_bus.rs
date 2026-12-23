//! For the daemons that end when they lose the bus. It is not in `mod.rs`, as not all crates that
//! have use for that have zbus.

use std::process::Command;
use std::time::{Duration, Instant};

use crate::support;

/// Run `daemon` on a bus of its own until it has `name`, end the bus, and see that it ends as a
/// failure, with which its unit starts it again.
pub fn ends_as_a_failure_without_its_bus(daemon: &mut Command, name: &str) {
    const LONG: Duration = Duration::from_secs(20);
    let Some(bus) = support::spawn() else {
        eprintln!("{} no dbus-daemon", support::SKIP_MARKER);
        return;
    };
    let mut daemon = daemon
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .spawn()
        .expect("run it");
    let start = Instant::now();
    let conn = zbus::blocking::connection::Builder::address(bus.address.as_str())
        .and_then(|builder| builder.build())
        .expect("a connection");
    let names = zbus::blocking::fdo::DBusProxy::new(&conn).expect("the bus");
    let name = zbus::names::BusName::try_from(name).expect("a name");
    while !names.name_has_owner(name.clone()).expect("an answer") {
        assert!(start.elapsed() < LONG, "it does not come up");
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        daemon.try_wait().expect("its state").is_none(),
        "it ended early"
    );
    drop(bus);
    let ended = loop {
        if let Some(status) = daemon.try_wait().expect("its state") {
            break status;
        }
        if start.elapsed() > LONG {
            let _ = daemon.kill();
            let _ = daemon.wait();
            panic!("it goes on");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(ended.code(), Some(1), "{ended}");
}
