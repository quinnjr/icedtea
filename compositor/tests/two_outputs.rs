//! What needs two outputs. The harness reads how many there are once for all tests of a process.

#[path = "support/x11.rs"]
mod x11;

use icedtea_contract::{Rectangle, WindowId};
use icedtea_harness::{
    Compositor, OutputChange, OutputManagerClient, TestClient, VirtualPointerClient,
};
use x11::*;
use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{ChangeWindowAttributesAux, ConnectionExt as _, EventMask};

fn spawn() -> Compositor {
    icedtea_harness::OUTPUTS.store(2, std::sync::atomic::Ordering::Relaxed);
    Compositor::spawn()
}

/// A client of either kind has its output move, get smaller, and move back. An X11 one is told
/// where it is each time.
// Mutation check: do not have the windows follow.
#[test]
fn windows_follow_their_output_that_is_moved() {
    let _x11_guard = x11_test_guard();
    if !xwayland_on_path() {
        eprintln!("SKIP: Xwayland is not installed on this host");
        return;
    }
    let comp = spawn();
    let Some(display) = comp.xwayland_display() else {
        eprintln!("SKIP: the compositor advertised no Xwayland DISPLAY");
        return;
    };
    let (conn, screen_num) = connect_with_retry(&display);
    let screen = conn.setup().roots[screen_num].clone();
    let win = map_managed_x11(&conn, &screen, 400, 300);
    let x11 = poll_for_window(&comp, map_timeout()).expect("no window").id;
    let wayland = TestClient::map_toplevel(&comp.socket, "follows.app", "Follows");
    comp.settle();
    let geometry = |id| {
        let windows = comp.snapshot().windows;
        windows.iter().find(|w| w.id == id).expect("gone").geometry
    };
    let windows = comp.snapshot().windows;
    let ids: Vec<WindowId> = windows.iter().map(|w| w.id).collect();
    assert_eq!(ids.len(), 2, "{windows:?}");
    let place = || {
        let geometry = conn.get_geometry(win).expect("ask").reply();
        let geometry = geometry.expect("a reply");
        (i32::from(geometry.x), i32::from(geometry.y))
    };
    let before: Vec<_> = ids.iter().map(|id| geometry(*id)).collect();
    let (x11_before, place_before) = (geometry(x11), place());

    let outputs = || OutputManagerClient::outputs(&comp.socket);
    let (x, y) = (before[0].x, before[0].y);
    let (home, others): (Vec<_>, Vec<_>) = outputs().into_iter().partition(|output| {
        let (left, top) = output.position;
        (left..left + 1280).contains(&x) && (top..top + 720).contains(&y)
    });
    let (home, other) = (&home[0], &others[0]);
    let position = |name: &str| {
        let outputs = outputs();
        let output = outputs.iter().find(|output| output.name == name);
        output.expect("it is there").position
    };
    let apply = |name: &str, change| {
        OutputManagerClient::apply(&comp.socket, name, change);
        comp.settle();
    };
    let is_told = || {
        let (dx, dy) = (
            geometry(x11).x - x11_before.x,
            geometry(x11).y - x11_before.y,
        );
        let is = |place: &x11rb::protocol::xproto::GetGeometryReply| {
            let expected = (place_before.0 + dx, place_before.1 + dy);
            (i32::from(place.x), i32::from(place.y)) == expected
        };
        assert!(
            poll_x_geometry(&conn, win, map_timeout(), is),
            "{:?}",
            place()
        );
    };
    // X11 has no clicks for a window at a negative place, so there is none.
    let (left, top) = home.position;
    apply(&other.name, OutputChange::Move(left - 1280, top - 300));
    assert_eq!(position(&other.name), (0, 0));
    assert_eq!(position(&home.name), (1280, 300));
    for (id, before) in ids.iter().zip(&before) {
        let (x, y) = (before.x - left + 1280, before.y - top + 300);
        assert_eq!(geometry(*id), Rectangle { x, y, ..*before });
    }
    is_told();
    apply(&home.name, OutputChange::Resize(420, 340));
    for id in &ids {
        let is = geometry(*id);
        assert!(is.x >= 1280 && is.y >= 300 && is.x < 1700, "{is:?}");
        assert!(is.width > 420 || is.x + is.width <= 1700, "{is:?}");
        assert!(is.height > 340 || is.y + is.height <= 640, "{is:?}");
    }
    is_told();
    apply(&home.name, OutputChange::Move(0, 300));
    is_told();
    wayland.detach();
}

/// A tool that has its own layout may ask for it whenever it is told of another one, which is
/// always so for one that starts above 0,0, or has a gap.
///
/// Mutation check: store and tell a move of all.
#[test]
fn a_client_that_wants_negative_places_is_not_told_again_and_again() {
    let comp = spawn();
    let places = [("HEADLESS-1", (0, 0)), ("HEADLESS-2", (200, -768))];
    assert!(OutputManagerClient::insist(&comp.socket, &places) <= 2);
    assert_eq!(OutputManagerClient::insist(&comp.socket, &places), 1);
    let outputs = OutputManagerClient::outputs(&comp.socket);
    let mut outputs: Vec<_> = outputs.into_iter().map(|o| (o.name, o.position)).collect();
    outputs.sort();
    let expected = [("HEADLESS-1", (0, 720)), ("HEADLESS-2", (200, 0))];
    assert_eq!(outputs, expected.map(|(name, at)| (name.to_owned(), at)));
}

/// Either one that is switched off and on again is where it was, and so is the other one, also
/// if nothing is said of a place.
// Mutation check: do not have `tell_outputs` place one that is off, and take the place in each
// head for one that a client asks for.
#[test]
fn an_output_that_is_off_for_a_while_comes_back_beside_the_other() {
    let comp = spawn();
    let places = || {
        let outputs = OutputManagerClient::outputs(&comp.socket);
        let mut outputs: Vec<_> = outputs.into_iter().map(|o| (o.name, o.position)).collect();
        outputs.sort();
        outputs
    };
    let before = places();
    for name in ["HEADLESS-1", "HEADLESS-2"] {
        OutputManagerClient::apply(&comp.socket, name, OutputChange::Disable);
        OutputManagerClient::apply(&comp.socket, name, OutputChange::Enable);
        assert_eq!(places(), before, "{name}");
    }
}

/// The pointer that gets to the same point of an X11 window in one step, right after that has
/// moved with its output, clicks where it is.
#[test]
#[ignore = "needs wlr 0.20.41, which tells X11 of such a step"]
fn a_click_right_after_the_outputs_moved_is_where_the_pointer_is() {
    const BTN_LEFT: u32 = 0x110;
    let _x11_guard = x11_test_guard();
    if !xwayland_on_path() {
        eprintln!("SKIP: Xwayland is not installed on this host");
        return;
    }
    let comp = spawn();
    let Some(display) = comp.xwayland_display() else {
        eprintln!("SKIP: the compositor advertised no Xwayland DISPLAY");
        return;
    };
    let (conn, screen_num) = connect_with_retry(&display);
    let screen = conn.setup().roots[screen_num].clone();
    let win = map_managed_x11(&conn, &screen, 400, 300);
    let id = poll_for_window(&comp, map_timeout()).expect("no window").id;
    let events = ChangeWindowAttributesAux::new().event_mask(EventMask::BUTTON_PRESS);
    conn.change_window_attributes(win, &events).expect("ask");
    conn.flush().expect("flush");
    comp.settle();
    let geometry = || {
        let windows = comp.snapshot().windows;
        windows.iter().find(|w| w.id == id).expect("gone").geometry
    };
    let mut pointer = VirtualPointerClient::spawn(&comp.socket);
    let mut click = |x: i32, y: i32| {
        // All outputs together are this large, whichever is above.
        pointer.motion_absolute(f64::from(x), f64::from(y), 1280, 1440);
        pointer.frame();
        pointer.button(BTN_LEFT, true);
        pointer.frame();
        pointer.button(BTN_LEFT, false);
        pointer.frame();
        pointer.pump();
        let deadline = std::time::Instant::now() + map_timeout();
        loop {
            match conn.poll_for_event().expect("connected") {
                Some(x11rb::protocol::Event::ButtonPress(it)) => {
                    return (it.event_x, it.event_y, it.root_x, it.root_y);
                }
                Some(_) => {}
                None => {
                    assert!(std::time::Instant::now() < deadline, "the click is lost");
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
        }
    };
    let outputs = OutputManagerClient::outputs(&comp.socket);
    let right = outputs.iter().find(|output| output.position == (1280, 0));
    let right = &right.expect("they are in a row").name;
    OutputManagerClient::apply(&comp.socket, right, OutputChange::Move(0, 720));
    let mut is_right = || {
        let is = geometry();
        let at = (is.x + 50, is.y + 28 + 60);
        // X11 hears of the move on another connection than of the pointer.
        let is_told = |it: &x11rb::protocol::xproto::GetGeometryReply| {
            (i32::from(it.x), i32::from(it.y)) == (is.x, is.y + 28)
        };
        assert!(poll_x_geometry(&conn, win, map_timeout(), is_told));
        let (x, y, root_x, root_y) = click(at.0, at.1);
        assert_eq!((i32::from(root_x), i32::from(root_y)), at);
        assert_eq!((x, y), (50, 60));
    };
    is_right();
    for y in [-720, 1440, -720] {
        OutputManagerClient::apply(&comp.socket, right, OutputChange::Move(0, y));
        is_right();
    }
}
