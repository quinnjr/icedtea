//! Losing the compositor is no failure: that is how a logout looks from here.

use std::os::unix::net::UnixListener;
use std::process::Command;

#[path = "../../session/tests/support/mod.rs"]
mod support;

/// As its unit has it, see `SuccessExitStatus=`.
// Mutation check: leave out one of the errors that a dead connection gives.
#[test]
fn a_compositor_that_is_gone_is_no_failure() {
    // It takes its name on the bus, which on the user's own may be taken.
    let Some(bus) = support::spawn() else {
        eprintln!("{} no dbus-daemon", support::SKIP_MARKER);
        return;
    };
    let dir = tempfile::tempdir().expect("a runtime dir");
    let socket = UnixListener::bind(dir.path().join("wayland-gone")).expect("a socket");
    std::thread::spawn(move || {
        for client in socket.incoming() {
            drop(client);
        }
    });
    let status = Command::new(env!("CARGO_BIN_EXE_icedtea-clipboard"))
        .env("XDG_RUNTIME_DIR", dir.path())
        .env("WAYLAND_DISPLAY", "wayland-gone")
        .env_remove("WAYLAND_SOCKET")
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .status()
        .expect("run it");
    assert_eq!(status.code(), Some(75), "{status}");
    let unit = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../session/launch/units/icedtea-clipboard.service"
    );
    let unit = std::fs::read_to_string(unit).expect("the unit");
    for line in ["SuccessExitStatus=75", "RestartForceExitStatus=75"] {
        assert!(unit.lines().any(|l| l == line), "{line}");
    }
}

/// It crashed just before. That is an error, with which the unit starts the daemon again, and
/// so is a bus that is not there.
// Mutation check: panic.
#[test]
fn a_start_without_a_compositor_or_a_bus_is_an_error_that_is_logged() {
    let dir = tempfile::tempdir().expect("a runtime dir");
    let _socket = UnixListener::bind(dir.path().join("wayland-there")).expect("a socket");
    for (display, says) in [
        ("wayland-none", "compositor"),
        ("wayland-there", "Clipboard"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_icedtea-clipboard"))
            .env("XDG_RUNTIME_DIR", dir.path())
            .env("WAYLAND_DISPLAY", display)
            .env_remove("WAYLAND_SOCKET")
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent/bus")
            .output()
            .expect("run it");
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(said.contains(says) && !said.contains("panicked"), "{said}");
    }
}
