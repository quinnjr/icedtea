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

/// Without a pointer over the canvas: the second display is chosen in a list, and goes to the other
/// side of the first by another.
// Mutation checks: leave out either list; have `pick_place` place nothing.
#[test]
fn the_other_display_is_chosen_and_moved_by_the_keys() {
    let [key_tab, key_enter, key_space, key_down] = [15, 28, 57, 108];
    let mut driver = open();
    assert!(driver.wait_state("displays.position", "1280 0", REACT));
    driver.wait_shown("displays_screen", true);
    let list = driver.alloc("displays_screen");
    driver.click(list.x + list.w / 2, list.y + list.h / 2);
    std::thread::sleep(Duration::from_millis(500));
    // It is open now, at the first display. The other list is the next one.
    for (keys, position) in [
        (&[key_down, key_enter][..], "0 0"),
        (&[key_tab, key_space, key_down, key_enter][..], "2560 0"),
    ] {
        for key in keys {
            driver.press_key(*key);
        }
        assert!(
            driver.wait_state("displays.position", position, REACT),
            "{position}: {:?}",
            driver.state("displays.position")
        );
    }
    assert_eq!(driver.state("displays.selected").as_deref(), Some("1"));
    assert!(driver.wait_state("displays.dirty", "true", REACT));
}

/// The bar is there for as long as there is something to apply, or to say, and its buttons are in
/// the same place each time.
// Mutation checks: do not have the text take the rest of the bar; keep the bar; keep "Applied".
#[test]
fn the_bar_comes_and_goes_with_what_there_is_to_apply() {
    let mut driver = open();
    assert!(driver.wait_state("displays.dirty", "false", REACT));

    assert!(!driver.is_shown("footer"));

    // Dirty the page so Apply is there. The drag also proves the model is up.
    let canvas = driver.alloc("displays_canvas");
    let y = canvas.y + canvas.h / 2;
    driver.drag((canvas.x + canvas.w / 4, y), (canvas.x + canvas.w - 8, y));
    assert!(
        driver.wait_state("displays.dirty", "true", REACT),
        "the drag never dirtied the page"
    );

    driver.wait_shown("apply", true);
    // Where they are in the window.
    let buttons = |driver: &SettingsDriver| {
        let canvas = driver.alloc("displays_canvas");
        let buttons = ["revert", "apply"].map(|id| driver.alloc(id));
        buttons.map(|it| (it.x - canvas.x, it.y - canvas.y, it.w, it.h))
    };
    let before = buttons(&driver);
    let apply = driver.alloc("apply");

    // Retry the click like the other pointer gates: a button sent back to back with the motion
    // that first entered the surface can be dropped before focus is assigned. Once the model is
    // clean there is nothing left to click.
    let mut applied = false;
    for _ in 0..5 {
        if driver.wait_state("displays.dirty", "false", Duration::from_millis(500)) {
            applied = true;
            break;
        }
        driver.click(apply.x + apply.w / 2, apply.y + apply.h / 2);
        if driver.wait_state("displays.dirty", "false", Duration::from_secs(5)) {
            applied = true;
            break;
        }
    }
    assert!(applied, "Apply never reached the compositor");
    // There is nothing to apply from the click on.
    assert!(driver.wait_state("displays.in_flight", "false", REACT));
    assert!(driver.wait_state("displays.dirty", "false", REACT));

    // It says so, without buttons, and then goes.
    driver.wait_shown("apply", false);
    driver.wait_shown("footer", false);

    // The display is on the other side now, and the window with it.
    driver.find_window();
    let canvas = driver.alloc("displays_canvas");
    let y = canvas.y + canvas.h / 2;
    driver.drag((canvas.x + canvas.w * 3 / 4, y), (canvas.x + 8, y));
    assert!(driver.wait_state("displays.dirty", "true", REACT));
    driver.wait_shown("apply", true);
    let after = buttons(&driver);
    assert_eq!(after, before);
}
