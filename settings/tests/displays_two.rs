//! The Displays page with two outputs: what needs a display to be dragged, which goes beside
//! the others.

#[path = "support/displays.rs"]
mod support;

use std::time::Duration;

use support::{REACT, SettingsDriver};

fn open() -> SettingsDriver {
    icedtea_harness::OUTPUTS.store(2, std::sync::atomic::Ordering::Relaxed);
    SettingsDriver::open("light", "displays")
}

/// A drag across the canvas moves a display and the model's rectangle follows, read out of the
/// probe report rather than off a pixel. It goes right beside the other one, wherever on that
/// side it is let go of, also when that is outside the canvas.
// Mutation check: delete the `PointerMotion` forwarding arm from `DrawingAreaC::on_event`.
#[test]
fn dragging_a_head_snaps_it_and_updates_the_model() {
    let mut driver = open();
    assert!(driver.wait_state("displays.dirty", "false", REACT));
    let canvas = driver.alloc("displays_canvas");
    let y = canvas.y + canvas.h / 2;
    let [left, right] = [1, 3].map(|part| canvas.x + canvas.w * part / 4);
    assert_eq!(driver.state("displays.position").as_deref(), Some("1280 0"));

    driver.drag((right, y), (canvas.x - 8, y + 5));
    assert!(
        driver.wait_state("displays.position", "-1280 0", REACT),
        "on the left of the other one; report said {:?}",
        driver.state("displays.position")
    );
    assert!(driver.wait_state("displays.dirty", "true", REACT));

    driver.drag((left, y), (canvas.x + canvas.w - 8, y - 5));
    assert!(
        driver.wait_state("displays.position", "1280 0", REACT),
        "and back; report said {:?}",
        driver.state("displays.position")
    );
    assert!(driver.wait_state("displays.dirty", "false", REACT));
    // Selecting it is part of the same gesture (contract §2.8).
    assert_eq!(driver.state("displays.selected").as_deref(), Some("0"));
}

/// The action cluster must not move when `displays_status` changes.
///
/// `displays_status` is rewritten at runtime — a Test/Apply fold sets
/// "Testing…"/"Applying…", the reply sets "Applied"/"Rejected", `on_outputs`
/// clears it — so a leading, content-sized status label would shift
/// Test/Revert/Apply by the width difference between one message and the
/// next. The footer instead leads with the buttons and gives the status label
/// the remaining width (`hexpand`), pinning the cluster to the footer's
/// leading edge. This is the same invariant `settings/src/app.rs::footer`
/// pins for the shared footer.
///
/// The status change is made observable without reading the label: a drag
/// dirties the page (`displays.dirty`), and a successful Apply returns it to
/// `false` with the status at "Applied" — a persistent model change.
///
/// Mutation check: restore the pre-fix order (`displays_status` first, no
/// `hexpand`); "Ready" and "Applied" have different widths, the centred
/// cluster shifts, and the `assert_eq!` below fails. Restore.
#[test]
fn the_displays_action_buttons_do_not_move_with_the_status_text() {
    let mut driver = open();
    assert!(driver.wait_state("displays.dirty", "false", REACT));

    // Dirty the page so Apply is live. The drag also proves the model is up.
    let canvas = driver.alloc("displays_canvas");
    let y = canvas.y + canvas.h / 2;
    driver.drag((canvas.x + canvas.w / 4, y), (canvas.x + canvas.w - 8, y));
    assert!(
        driver.wait_state("displays.dirty", "true", REACT),
        "the drag never dirtied the page"
    );

    // The status is still "Ready" here: the drag dirties the model but does
    // not touch `displays_status`. Read the cluster's pinned geometry.
    let test_before = driver.alloc("displays_test");
    let apply_before = driver.alloc("displays_apply");

    // Apply moves the status text "Ready" -> "Applying…" -> "Applied" and the
    // reply returns `displays.dirty` to false. Retry the click like the other
    // pointer gates: a button sent back to back with the motion that first
    // entered the surface can be dropped before focus is assigned. Apply is
    // not a toggle -- once the model is clean a retry re-sends the same
    // request -- so re-clicking is safe here; only the *wait* window matters,
    // and a tight one loses the race under load (the displays page is the
    // slowest settings surface). Give each attempt a real window and stop as
    // soon as the model is clean.
    let mut applied = false;
    for _ in 0..5 {
        if driver.wait_state("displays.dirty", "false", Duration::from_millis(500)) {
            applied = true;
            break;
        }
        driver.click(
            apply_before.x + apply_before.w / 2,
            apply_before.y + apply_before.h / 2,
        );
        if driver.wait_state("displays.dirty", "false", Duration::from_secs(5)) {
            applied = true;
            break;
        }
    }
    assert!(applied, "Apply never reached the compositor");
    // There is nothing to apply from the click on.
    assert!(driver.wait_state("displays.in_flight", "false", REACT));
    assert!(driver.wait_state("displays.dirty", "false", REACT));

    let test_after = driver.alloc("displays_test");
    let apply_after = driver.alloc("displays_apply");
    assert_eq!(
        test_after.x, test_before.x,
        "Test moved with the status text: {test_before:?} -> {test_after:?}"
    );
    assert_eq!(
        apply_after.x, apply_before.x,
        "Apply moved with the status text: {apply_before:?} -> {apply_after:?}"
    );
}
