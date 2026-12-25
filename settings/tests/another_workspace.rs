//! The settings that are open on another workspace, with the real compositor on a bus.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;
#[path = "support/displays.rs"]
mod support;

use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use icedtea_harness::DbCommand;
use support::{REACT, SettingsDriver, TEST_THEME};

/// Who starts them again gets to see them, wherever they are.
// Mutation check: have the compositor not switch in `DbCommand::Focus`.
#[test]
fn settings_that_are_on_another_workspace_come_to_the_front() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    private_bus::point_session_bus_at(&bus.address);
    let driver = SettingsDriver::open_on_bus(TEST_THEME, "behavior", Some(&bus.address));
    let compositor = &driver.compositor;
    let (_service, _emitter) = icedtea_harness::spawn_service(
        compositor.events.clone(),
        compositor.commands.clone(),
        Arc::default(),
        compositor.wake_handle(),
    );
    compositor.send(DbCommand::SetWorkspace(1));
    assert_eq!(compositor.snapshot().active_workspace, 1);

    let mut again = Command::new(env!("CARGO_BIN_EXE_icedtea-settings"))
        .args(["--page", "workspaces"])
        // It has no need of a display.
        .env("WAYLAND_DISPLAY", "none")
        .stderr(Stdio::null())
        .spawn()
        .expect("it starts");
    let deadline = Instant::now() + REACT;
    let status = loop {
        if let Some(status) = again.try_wait().expect("it is ours") {
            break status;
        }
        if Instant::now() > deadline {
            let _ = again.kill();
            let _ = again.wait();
            panic!("it is still there");
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    assert!(status.success());
    let snapshot = compositor.snapshot();
    assert_eq!(snapshot.active_workspace, 0);
    assert!(snapshot.windows[0].focused, "{:?}", snapshot.windows);
    driver.wait_shown("workspaces", true);
}
