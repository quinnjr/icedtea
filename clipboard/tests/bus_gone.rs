//! Losing the bus ends the daemon as a failure, and its unit starts it again.

use std::os::unix::net::UnixListener;
use std::process::Command;

use icedtea_contract::CLIP_BUS_NAME;

#[path = "../../session/tests/support/mod.rs"]
mod support;
#[path = "../../session/tests/support/without_bus.rs"]
mod without_bus;

// Mutation check: go on without it, or end as if all were well.
#[test]
fn a_daemon_that_the_bus_dropped_ends_as_a_failure() {
    let dir = tempfile::tempdir().expect("a runtime dir");
    let _socket = UnixListener::bind(dir.path().join("wayland-silent")).expect("a socket");
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_icedtea-clipboard"));
    daemon
        .env("XDG_RUNTIME_DIR", dir.path())
        .env("WAYLAND_DISPLAY", "wayland-silent")
        .env_remove("WAYLAND_SOCKET");
    without_bus::ends_as_a_failure_without_its_bus(&mut daemon, CLIP_BUS_NAME);
}
