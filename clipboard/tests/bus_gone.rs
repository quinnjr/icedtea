//! Losing the bus ends the daemon as a failure, and its unit starts it again.

use std::os::unix::net::UnixListener;
use std::process::Command;
use std::time::{Duration, Instant};

use icedtea_contract::CLIP_BUS_NAME;

#[path = "../../session/tests/support/mod.rs"]
mod support;

const LONG: Duration = Duration::from_secs(20);

// Mutation check: go on without it, or end as if all were well.
#[test]
fn a_daemon_that_the_bus_dropped_ends_as_a_failure() {
    let Some(bus) = support::spawn() else {
        eprintln!("{} no dbus-daemon", support::SKIP_MARKER);
        return;
    };
    let dir = tempfile::tempdir().expect("a runtime dir");
    let _socket = UnixListener::bind(dir.path().join("wayland-silent")).expect("a socket");
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_icedtea-clipboard"))
        .env("XDG_RUNTIME_DIR", dir.path())
        .env("WAYLAND_DISPLAY", "wayland-silent")
        .env_remove("WAYLAND_SOCKET")
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .spawn()
        .expect("run it");
    let start = Instant::now();
    let conn = zbus::blocking::connection::Builder::address(bus.address.as_str())
        .and_then(|builder| builder.build())
        .expect("a connection");
    let names = zbus::blocking::fdo::DBusProxy::new(&conn).expect("the bus");
    let name = zbus::names::BusName::try_from(CLIP_BUS_NAME).expect("a name");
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
