//! Losing the compositor is no failure: that is how a logout looks from here.

use std::os::unix::net::UnixListener;
use std::process::Command;

/// As its unit has it, see `SuccessExitStatus=`.
// Mutation check: leave out one of the errors that a dead connection gives.
#[test]
fn a_compositor_that_is_gone_is_no_failure() {
    let dir = tempfile::tempdir().expect("a runtime dir");
    let socket = UnixListener::bind(dir.path().join("wayland-gone")).expect("a socket");
    std::thread::spawn(move || {
        for client in socket.incoming() {
            drop(client);
        }
    });
    let status = Command::new(env!("CARGO_BIN_EXE_icedtea-shell"))
        .env("XDG_RUNTIME_DIR", dir.path())
        .env("WAYLAND_DISPLAY", "wayland-gone")
        .env_remove("WAYLAND_SOCKET")
        // No settings to wait for.
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .status()
        .expect("run it");
    assert_eq!(status.code(), Some(75), "{status}");
    let unit = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../session/launch/units/icedtea-shell.service"
    );
    let unit = std::fs::read_to_string(unit).expect("the unit");
    for line in ["SuccessExitStatus=75", "RestartForceExitStatus=75"] {
        assert!(unit.lines().any(|l| l == line), "{line}");
    }
}
