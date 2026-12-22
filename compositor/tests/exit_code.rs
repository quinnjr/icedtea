//! What the real binary exits with. The session's unit restarts a compositor
//! that failed, and takes a clean exit for a logout.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for<T>(what: &str, mut poll: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(found) = poll() {
            return found;
        }
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Start a compositor on a bus and in a runtime directory of its own. `None`
/// without a `dbus-daemon`.
fn compositor(dir: &Path, backends: &str) -> Option<(Killed, Killed, String)> {
    let bus = Command::new("dbus-daemon")
        .args(["--session", "--nofork", "--print-address"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(bus) = bus else {
        eprintln!("LEXSKIP: no dbus-daemon on PATH");
        return None;
    };
    let mut bus = Killed(bus);
    let mut address = String::new();
    BufReader::new(bus.0.stdout.take().expect("piped"))
        .read_line(&mut address)
        .expect("the bus address");
    let address = address.trim().to_string();
    let compositor = Command::new(env!("CARGO_BIN_EXE_icedtea-compositor"))
        .env("XDG_RUNTIME_DIR", dir)
        .env("DBUS_SESSION_BUS_ADDRESS", &address)
        .env("ICEDTEA_REGISTRY_DB", dir.join("registry.redb"))
        .env("WLR_BACKENDS", backends)
        .env("WLR_RENDERER", "pixman")
        .env("LIBSEAT_BACKEND", "noop")
        .env_remove("WLR_LIBINPUT_NO_DEVICES")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DISPLAY")
        .spawn()
        .expect("spawn the compositor");
    Some((Killed(compositor), bus, address))
}

fn exit(compositor: &mut Killed) -> ExitStatus {
    wait_for("the compositor to exit", || {
        compositor.0.try_wait().expect("wait")
    })
}

/// libinput without a device does not start. The noop seat hands out none
/// that the user may not open anyway, which is all of them.
#[test]
fn a_backend_that_does_not_start_is_a_failure() {
    let dir = tempfile::tempdir().expect("tempdir");
    if let Some((mut compositor, _bus, _)) = compositor(dir.path(), "headless,libinput") {
        assert_eq!(exit(&mut compositor).code(), Some(1));
    }
}

#[test]
fn being_told_to_leave_is_not() {
    let dir = tempfile::tempdir().expect("tempdir");
    let Some((mut compositor, _bus, address)) = compositor(dir.path(), "headless") else {
        return;
    };
    let conn = zbus::blocking::connection::Builder::address(address.as_str())
        .and_then(|builder| builder.build())
        .expect("connect to the bus");
    let quit = || {
        conn.call_method(
            Some(icedtea_contract::COMPOSITOR_BUS_NAME),
            icedtea_contract::COMPOSITOR_PATH,
            Some(icedtea_contract::COMPOSITOR_IFACE),
            "Quit",
            &(),
        )
    };
    wait_for("the compositor to take a call", || quit().ok());
    assert_eq!(exit(&mut compositor).code(), Some(0));
}
