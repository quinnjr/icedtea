//! What the real binary exits with. The session's unit restarts a compositor
//! that failed, and takes a clean exit for a logout.

#[path = "support/binary.rs"]
mod binary;

use binary::{compositor, exit, wait_for};

fn input_devices_can_be_opened() -> bool {
    let devices = std::fs::read_dir("/dev/input").into_iter().flatten();
    devices.flatten().any(|device| {
        device.file_name().to_string_lossy().starts_with("event")
            && std::fs::File::open(device.path()).is_ok()
    })
}

/// libinput without a device does not start. The noop seat hands out none
/// that the user may not open anyway, which is all of them.
#[test]
fn a_backend_that_does_not_start_is_a_failure() {
    // Someone who may open one, like root or the group `input`, has a backend
    // that starts.
    if input_devices_can_be_opened() {
        eprintln!("LEXSKIP: this user may open input devices");
        return;
    }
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
    let conn = icedtea_bus::connect(zbus::connection::Builder::address(address.as_str()))
        .expect("connect to the bus");
    let quit = || {
        conn.call_method(
            Some(icedtea_contract::COMPOSITOR_BUS_NAME),
            icedtea_contract::COMPOSITOR_PATH,
            Some(icedtea_contract::COMPOSITOR_IFACE),
            "Quit",
            &icedtea_contract::Expiry::of_now(),
        )
    };
    // It may be gone before its answer is.
    wait_for("the compositor to take a call", || {
        let is_taken = quit().is_ok();
        (is_taken || compositor.0.try_wait().is_ok_and(|it| it.is_some())).then_some(())
    });
    assert_eq!(exit(&mut compositor).code(), Some(0));
}
