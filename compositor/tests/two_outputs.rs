//! What needs two outputs. The harness reads how many there are once for all tests of a process.

#[path = "support/x11.rs"]
mod x11;

use icedtea_contract::{Rectangle, WindowId};
use icedtea_harness::{Compositor, OutputChange, OutputManagerClient, TestClient};
use x11::*;
use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::ConnectionExt as _;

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
/// always so for one that starts above 0,0.
///
/// Mutation check: have `output_configuration_applied` not go through `place_outputs`.
#[test]
fn a_client_that_wants_negative_places_is_not_told_again_and_again() {
    let comp = spawn();
    let places = [("HEADLESS-1", (0, 0)), ("HEADLESS-2", (200, -768))];
    assert!(OutputManagerClient::insist(&comp.socket, &places) <= 2);
    assert_eq!(OutputManagerClient::insist(&comp.socket, &places), 1);
    let outputs = OutputManagerClient::outputs(&comp.socket);
    let mut outputs: Vec<_> = outputs.into_iter().map(|o| (o.name, o.position)).collect();
    outputs.sort();
    let expected = [("HEADLESS-1", (0, 768)), ("HEADLESS-2", (200, 0))];
    assert_eq!(outputs, expected.map(|(name, at)| (name.to_owned(), at)));
}
