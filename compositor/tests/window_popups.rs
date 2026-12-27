//! The popups of a window that gets to another output. The harness reads how many outputs there
//! are once for all tests of a process.

use icedtea_contract::Rectangle;
use icedtea_harness::{
    Compositor, OutputChange, OutputManagerClient, PopupAnchor, PopupConstraint, PopupGravity,
    PopupSpec, TestClient, VirtualKeyboardClient, VirtualPointerClient,
};

const APP: &str = "popup.app";
const LEFT: u32 = 0x110;

fn spawn() -> Compositor {
    icedtea_harness::OUTPUTS.store(2, std::sync::atomic::Ordering::Relaxed);
    Compositor::spawn()
}

/// The names of the two outputs, from left to right.
fn left_and_right(comp: &Compositor) -> [String; 2] {
    let mut outputs = OutputManagerClient::outputs(&comp.socket);
    outputs.sort_by_key(|output| output.position.0);
    let names: Vec<_> = outputs.into_iter().map(|output| output.name).collect();
    names.try_into().expect("two outputs")
}

/// Where the client's part of the window is.
fn content(comp: &Compositor) -> Rectangle {
    let windows = comp.snapshot().windows;
    let window = windows.iter().find(|w| w.app_id == APP).expect("gone");
    icedtea_compositor::decoration::content_rect(window.geometry, true)
}

fn go(comp: &Compositor, pointer: &mut VirtualPointerClient, (x, y): (i32, i32)) {
    pointer.motion_absolute(f64::from(x), f64::from(y), 2560, 720);
    pointer.frame();
    pointer.pump();
    comp.settle();
}

/// A window opens where the pointer is.
fn window_at(comp: &Compositor, pointer: &mut VirtualPointerClient, at: (i32, i32)) -> TestClient {
    go(comp, pointer, at);
    let window = TestClient::map_toplevel(&comp.socket, APP, "Popups");
    comp.settle();
    window
}

/// Press the left button in the middle of the window, and return the serial of that.
fn press(comp: &Compositor, pointer: &mut VirtualPointerClient, window: &mut TestClient) -> u32 {
    let at = content(comp);
    let buttons = window.pointer_buttons().len();
    go(comp, pointer, (at.x + at.width / 2, at.y + at.height / 2));
    pointer.button(LEFT, true);
    pointer.frame();
    pointer.pump();
    assert!(window.wait_until(|w| w.pointer_buttons().len() > buttons));
    window.last_pointer_serial().expect("of the press")
}

fn release(comp: &Compositor, pointer: &mut VirtualPointerClient) {
    pointer.button(LEFT, false);
    pointer.frame();
    pointer.pump();
    comp.settle();
}

/// A popup at the right edge of a window that is so wide, which is to stay on the screen.
fn beside(width: i32) -> PopupSpec {
    PopupSpec::new(300, 50)
        .anchor_rect(width - 1, 10, 1, 1)
        .anchor(PopupAnchor::BottomRight)
        .gravity(PopupGravity::BottomRight)
        .constraint(PopupConstraint::SlideX)
}

/// A list of completions, say, goes to the other output with its window, and is not pushed back
/// to the one that it opened on.
// Mutation check: go by the output that it opened on.
#[test]
fn a_reactive_popup_goes_to_another_output_with_its_window() {
    let comp = spawn();
    let mut pointer = VirtualPointerClient::spawn(&comp.socket);
    let mut window = window_at(&comp, &mut pointer, (300, 300));
    let before = content(&comp);
    assert!(before.x + before.width <= 1280, "{before:?}");
    window.open_popup(beside(before.width).reactive(true));

    let serial = press(&comp, &mut pointer, &mut window);
    window.request_move(serial);
    comp.settle();
    let middle = (before.x + before.width / 2, before.y + before.height / 2);
    go(
        &comp,
        &mut pointer,
        (middle.0 + 1300 - before.x, middle.1 + 30),
    );
    release(&comp, &mut pointer);

    let after = content(&comp);
    assert!(after.x >= 1280, "{after:?}");
    assert!(after.x + after.width + 300 <= 2560, "it has room there");
    assert!(
        window.wait_until(|w| w.popup_configured().is_some_and(|at| at.0 == after.width)),
        "{:?} in {after:?}",
        window.popup_configured()
    );
    assert_eq!(comp.popups_dismissed(), 0);
    window.detach();
}

/// The output of a window goes off, and the one that is left is smaller. A menu closes, and the
/// window has the keyboard. A popup without a grab stays, and is placed anew if it is reactive.
// Mutation checks: close none; close what has no grab as well; close what is on its own output
// still; go by the output that a popup opened on for where it is.
#[test]
fn a_window_whose_output_goes_off_keeps_no_menu_open() {
    for is_maximized in [false, true] {
        for has_grab in [true, false] {
            let case = format!("maximized {is_maximized}, grab {has_grab}");
            let comp = spawn();
            let [left, right] = left_and_right(&comp);
            let mut pointer = VirtualPointerClient::spawn(&comp.socket);
            let _keyboard = VirtualKeyboardClient::spawn(&comp.socket);
            let mut window = window_at(&comp, &mut pointer, (1700, 300));
            if is_maximized {
                window.request_maximize(true);
                window.pump();
                comp.settle();
            }
            assert!(window.wait_until(TestClient::toplevel_has_keyboard));
            let before = content(&comp);
            assert!(before.x >= 1280, "{case}: {before:?}");
            let serial = press(&comp, &mut pointer, &mut window);
            release(&comp, &mut pointer);
            if has_grab {
                window.open_popup(beside(before.width).grab(serial));
                assert!(window.wait_until(|w| w.popup_has_keyboard(0)), "{case}");
            } else {
                window.open_popup(beside(before.width).reactive(true));
            }

            let smaller = OutputChange::Resize(900, 720);
            OutputManagerClient::apply(&comp.socket, &left, smaller);
            comp.settle();
            window.pump();
            assert_eq!(comp.popups_dismissed(), 0, "{case}: its output is there");
            let placed = window.popup_configure_count(0);
            OutputManagerClient::apply(&comp.socket, &right, OutputChange::Disable);
            comp.settle();
            let after = content(&comp);
            assert!(after.x >= 0 && after.x < 900, "{case}: {after:?}");
            if has_grab {
                assert_eq!(comp.popups_dismissed(), 1, "{case}");
                assert!(window.wait_until(TestClient::popup_done), "{case}");
                assert!(
                    window.wait_until(TestClient::toplevel_has_keyboard),
                    "{case}: the window has the keyboard"
                );
            } else {
                assert!(
                    window.wait_until(|w| w.popup_configure_count(0) > placed),
                    "{case}: it is placed anew"
                );
                let (x, _, width, _) = window.popup_configured().expect("placed");
                let x = after.x + x;
                assert!(x >= 0 && x + width <= 900, "{case}: {x} in {after:?}");
                assert_eq!(comp.popups_dismissed(), 0, "{case}");
                assert!(!window.popup_done(), "{case}");
            }
            window.detach();
        }
    }
}

/// A menu closes when its window gets to another output, even if it has room there.
// Mutation check: close only what has no room.
#[test]
fn a_menu_that_fits_on_the_other_output_closes_too() {
    let comp = spawn();
    let [_, right] = left_and_right(&comp);
    let mut pointer = VirtualPointerClient::spawn(&comp.socket);
    let _keyboard = VirtualKeyboardClient::spawn(&comp.socket);
    let mut window = window_at(&comp, &mut pointer, (1700, 300));
    assert!(window.wait_until(TestClient::toplevel_has_keyboard));
    assert!(content(&comp).x >= 1280);
    let serial = press(&comp, &mut pointer, &mut window);
    release(&comp, &mut pointer);
    window.open_popup(beside(20).grab(serial));
    assert!(window.wait_until(|w| w.popup_has_keyboard(0)));
    let (x, y, width, height) = window.popup_configured().expect("placed");

    OutputManagerClient::apply(&comp.socket, &right, OutputChange::Disable);
    comp.settle();
    let after = content(&comp);
    let (x, y) = (after.x + x, after.y + y);
    assert!(x >= 0 && x + width <= 1280, "it has room: {x}");
    assert!(y >= 0 && y + height <= 720, "it has room: {y}");
    assert_eq!(comp.popups_dismissed(), 1);
    assert!(window.wait_until(TestClient::popup_done));
    assert!(window.wait_until(TestClient::toplevel_has_keyboard));
    window.detach();
}
