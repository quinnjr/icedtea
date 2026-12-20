//! The cross-page interaction gate M5 contract §2.8 assigns to P4.
//!
//! It drives the real `icedtea-settings` binary under `icedtea_harness`,
//! stands up its own `org.icedtea.Compositor` service and records the
//! `ReloadConfig` calls it receives (plan P4-D13); it skips visibly when the
//! isolated bus cannot be started, the same posture `settings/tests/
//! live_apply.rs` takes with the real compositor.
//!
//! ## Why a private bus, not the developer's session bus
//!
//! The brief this test file was written from (and `zbus`'s worked-example
//! idiom generally) claims `org.icedtea.Compositor` on
//! `zbus::blocking::connection::Builder::session()` — the developer's own,
//! real session bus. `settings/src/compositor_reload.rs`'s `ReloadClient::
//! on_bus` doc (read-only, not edited here) already records why that is
//! wrong for a test: "a unit test that reached the developer's live bus
//! would blocking-call `ReloadConfig` on whatever owns
//! `org.icedtea.Compositor` there — forcing a real compositor to reload
//! mid-`cargo test`", and `settings/src/ipc/reload.rs`'s
//! `spawn_worker_on_bus` doc records the same finding independently
//! ("finding 15"). This test drives the *actual* `icedtea-settings` binary
//! rather than calling `ReloadClient` directly, so it cannot pass a bus
//! address the way those unit tests do — the only knob the production
//! reload worker reads is `$DBUS_SESSION_BUS_ADDRESS`
//! (`ReloadClient::new` -> `zbus::blocking::Connection::session()`). So this
//! test starts its own private `dbus-daemon`, serves the recording mock
//! there, and points the spawned child's `DBUS_SESSION_BUS_ADDRESS` at it
//! (via `SettingsDriver::open_on_bus`) — the developer's real session bus is
//! never touched, and a `ReloadConfig` call has nowhere else to land but the
//! mock.

#[path = "support/displays.rs"]
mod support;

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use icedtea_contract::{COMPOSITOR_BUS_NAME, COMPOSITOR_PATH};
use support::{REACT, SettingsDriver, TEST_THEME};

/// How long a freshly spawned `dbus-daemon` gets to print its address.
const BUS_BOOT: Duration = Duration::from_secs(5);

/// A private session-bus instance this test owns outright, killed on drop.
///
/// Reconciliation: the brief's literal test claims `org.icedtea.Compositor`
/// on the developer's own session bus (see the module docs above for why
/// that is wrong here) and skips only when that bus is unavailable or the
/// name already owned. This type replaces that posture with a bus nothing
/// else is using, so "already owned" cannot happen — the only remaining skip
/// condition is "no `dbus-daemon` binary" / "it never printed an address".
struct PrivateBus {
    address: String,
    child: Child,
}

impl PrivateBus {
    /// Spawn `dbus-daemon --session --nofork --print-address` and read its
    /// first line of stdout as the bus address. `None` if the binary is
    /// missing or never prints one within [`BUS_BOOT`] — the visible-skip
    /// path every gate in this suite that depends on external state takes.
    fn spawn() -> Option<PrivateBus> {
        let mut child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let stdout = child.stdout.take()?;
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let started = Instant::now();
        // `read_line` blocks, but a `dbus-daemon` that boots at all writes
        // its address within milliseconds; `BUS_BOOT` only bounds a daemon
        // that never will (the process is still reaped either way).
        if reader.read_line(&mut line).ok()? == 0 || started.elapsed() > BUS_BOOT {
            let _ = child.kill();
            return None;
        }
        let address = line.trim().to_string();
        if address.is_empty() {
            let _ = child.kill();
            return None;
        }
        Some(PrivateBus { address, child })
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The recording stand-in for a running compositor: it answers `ReloadConfig`
/// and counts the calls. Method names are PascalCase on the wire, which is
/// exactly the regression inherited decision 10 exists for.
struct RecordingCompositor {
    calls: Arc<AtomicUsize>,
}

#[zbus::interface(name = "org.icedtea.Compositor")]
impl RecordingCompositor {
    fn reload_config(&self) {
        self.calls.fetch_add(1, Ordering::SeqCst);
    }
}

/// Contract §2.8: Apply reaches `ReloadConfig`.
///
/// This is the sole end-to-end Apply->ReloadConfig proof. It skips visibly
/// (emitting a distinctive, greppable `LEXSKIP:` marker) when no `dbus-daemon`
/// is on `PATH`, so a green run without it is machine-detectable rather than
/// silently vacuous. **CI must provide `dbus-daemon` for this gate to actually
/// run** — grep the test log for `LEXSKIP: apply_reaches_reload_config_on_the_mock`
/// and fail the pipeline if it appears.
///
/// Mutation check: rename `reload_config` below to some other name (e.g.
/// `reload_cfg`) so `zbus::interface`'s default PascalCase conversion no
/// longer produces the `ReloadConfig` member `settings/src/
/// compositor_reload.rs` actually calls; the recorder never sees a call and
/// this fails. Restore. (That file is read-only for P4 — perform the
/// mutation here, in the test's own mock, never there.)
#[test]
fn apply_reaches_reload_config_on_the_mock() {
    let Some(bus) = PrivateBus::spawn() else {
        eprintln!(
            "LEXSKIP: apply_reaches_reload_config_on_the_mock skipped — no dbus-daemon (could not start a private session bus)"
        );
        return;
    };

    let calls = Arc::new(AtomicUsize::new(0));
    let _service = zbus::blocking::connection::Builder::address(bus.address.as_str())
        .expect("connect to the private bus")
        .name(COMPOSITOR_BUS_NAME)
        .expect("claim the bus name")
        .serve_at(
            COMPOSITOR_PATH,
            RecordingCompositor {
                calls: Arc::clone(&calls),
            },
        )
        .expect("serve the interface")
        .build()
        .expect("build the service");

    let mut driver = SettingsDriver::open_on_bus(TEST_THEME, "behavior", Some(&bus.address));

    // Dirty the model with a switch, which enables Apply, and click that.
    //
    // A `GtkSwitch` alternates, and a frame can take seconds here: a click
    // taken for lost may only be late, and the retry then undoes it. Apply is
    // insensitive on the clean model that leaves, however often it is clicked.
    // So every round starts from what the app says its model is, and is given
    // up once the app has said "clean" for a while without having applied.
    //
    // The action cluster leads the footer (`#status` follows with `hexpand`),
    // so the buttons' positions do not depend on the status text — the
    // invariant the footer regression broke. Assert Apply is fully inside the
    // window, then click it.
    const SETTLED: Duration = Duration::from_secs(10);
    let switch = driver.alloc("behavior_raise_on_focus");
    let mut called = false;
    for _ in 0..8 {
        if !driver.unsaved() {
            driver.click(switch.x + switch.w / 2, switch.y + switch.h / 2);
            if driver.wait_for_status_change("", SETTLED) != Some(true) {
                continue;
            }
        }
        let apply = driver.alloc("apply");
        assert!(
            apply.x + apply.w <= driver.window_right(),
            "Apply ({apply:?}) must be fully inside the window (right edge {})",
            driver.window_right()
        );
        driver.click(apply.x + apply.w / 2, apply.y + apply.h / 2);
        let deadline = Instant::now() + REACT;
        let mut unsaved = Instant::now();
        while Instant::now() < deadline
            && unsaved.elapsed() < SETTLED
            && calls.load(Ordering::SeqCst) == 0
        {
            if driver.unsaved() {
                unsaved = Instant::now();
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        if calls.load(Ordering::SeqCst) > 0 {
            called = true;
            break;
        }
    }
    assert!(called, "Apply never reached the compositor");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "Apply must reach ReloadConfig exactly once"
    );
}
