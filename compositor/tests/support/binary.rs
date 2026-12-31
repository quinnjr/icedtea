//! The real compositor binary, for what only a process of its own can show.

#![allow(
    dead_code,
    reason = "compiled into every test binary that declares it; not each uses every helper"
)]

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

pub struct Killed(pub Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The limit is for a program that never gets there. To start on a machine that others keep busy has
/// taken more than 20 s, for what is done within 0.1 s otherwise.
pub fn wait_for<T>(what: &str, mut poll: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(60);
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
pub fn compositor(dir: &Path, backends: &str) -> Option<(Killed, Killed, String)> {
    let (bus, address) = bus()?;
    let compositor = Killed(command(dir, backends, &address).spawn().expect("spawn"));
    Some((compositor, bus, address))
}

/// A session bus of the test's own. `None` without a `dbus-daemon`.
pub fn bus() -> Option<(Killed, String)> {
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
    Some((bus, address))
}

/// The real binary, on that bus and in a runtime directory of its own.
pub fn command(dir: &Path, backends: &str, address: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_icedtea-compositor"));
    command
        .env("XDG_RUNTIME_DIR", dir)
        .env("DBUS_SESSION_BUS_ADDRESS", address)
        // Nor may it hold up the sleep of the machine that the tests run on.
        .env("DBUS_SYSTEM_BUS_ADDRESS", address)
        .env("ICEDTEA_REGISTRY_DB", dir.join("registry.redb"))
        .env("WLR_BACKENDS", backends)
        .env("WLR_RENDERER", "pixman")
        .env("LIBSEAT_BACKEND", "noop")
        .env_remove("WLR_LIBINPUT_NO_DEVICES")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("RUNTIME_DIRECTORY")
        .env_remove("DISPLAY");
    command
}

pub fn exit(compositor: &mut Killed) -> ExitStatus {
    wait_for("the compositor to exit", || {
        compositor.0.try_wait().expect("wait")
    })
}
