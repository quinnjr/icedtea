//! For the daemons that end when they lose the bus. It is not in `mod.rs`, as not all crates that
//! have use for that have zbus.

use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

use crate::support;

/// Run `daemon` on a bus of its own until it has `name`, end the bus, and see that it ends as a
/// failure, with which its unit starts it again.
pub fn ends_as_a_failure_without_its_bus(daemon: &mut Command, name: &str) {
    if let Some(ended) = ended_by(daemon, name, |_, bus| drop(bus)) {
        assert_eq!(ended.code(), Some(1), "{ended}");
    }
}

/// Run `daemon` on a bus of its own until it has `name`, `end` it, and see how it ends. What
/// `end` returns is kept until then. `None` if there is no bus.
pub fn ended_by<T>(
    daemon: &mut Command,
    name: &str,
    end: impl FnOnce(&Child, support::PrivateBus) -> T,
) -> Option<ExitStatus> {
    const LONG: Duration = Duration::from_secs(20);
    let Some(bus) = support::spawn() else {
        eprintln!("{} no dbus-daemon", support::SKIP_MARKER);
        return None;
    };
    let mut daemon = daemon
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .spawn()
        .expect("run it");
    let start = Instant::now();
    let conn = icedtea_bus::connect(zbus::connection::Builder::address(bus.address.as_str()))
        .expect("a connection");
    let names = icedtea_bus::block_on(zbus::fdo::DBusProxy::new(conn.inner())).expect("the bus");
    let name = zbus::names::BusName::try_from(name).expect("a name");
    while !icedtea_bus::block_on(names.name_has_owner(name.clone())).expect("an answer") {
        assert!(start.elapsed() < LONG, "it does not come up");
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        daemon.try_wait().expect("its state").is_none(),
        "it ended early"
    );
    let _kept = end(&daemon, bus);
    loop {
        if let Some(status) = daemon.try_wait().expect("its state") {
            return Some(status);
        }
        if start.elapsed() > LONG {
            let _ = daemon.kill();
            let _ = daemon.wait();
            panic!("it goes on");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
