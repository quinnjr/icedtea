//! What needs two outputs. The harness reads how many there are once for all tests of a process.

#[allow(dead_code)]
#[path = "support/terminal.rs"]
mod terminal;
#[path = "support/x11.rs"]
mod x11;

use icedtea_compositor::dbus::DbCommand;
use icedtea_contract::{Event, Rectangle, WindowId};
use icedtea_harness::{
    Compositor, OutputChange, OutputManagerClient, OutputPowerClient, PopupSpec, ScreencopyClient,
    SessionLockClient, TestClient, VirtualKeyboardClient, VirtualPointerClient,
};
use terminal::{CELL, NO_CELL, Terminal};
use x11::*;
use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt as _, EventMask,
};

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

/// A menu of an X11 window goes along with it, and so does the menu of that one, to where the
/// window is brought if its output is smaller now. One that does not say whose it is goes along
/// with the output it is on, also where the title bar of a window would be out of reach, and is
/// brought in if that is smaller. One that has another size since it was shown keeps that.
// Mutation checks: do not have them follow; go by the output for all; take the first window up
// only; do not tell the client; give it the size that it was shown with; have what is at the
// edge brought in like a window; never bring it in.
#[test]
fn x11_menus_follow_their_window_when_its_output_is_moved() {
    x11_menus_follow(false);
}

/// They do so while the session is locked as well, and are there once it is not any more.
// Mutation check: go through the band as a whole, which is hidden then.
#[test]
fn x11_menus_follow_their_window_while_the_session_is_locked() {
    x11_menus_follow(true);
}

fn x11_menus_follow(is_locked: bool) {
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
    comp.settle();
    let window = || {
        let windows = comp.snapshot().windows;
        windows.iter().find(|w| w.id == x11).expect("gone").geometry
    };
    // Not where it will be brought in to anyhow.
    let first = window();
    let to = ConfigureWindowAux::new().x(first.x + 500).y(first.y + 300);
    conn.configure_window(win, &to).expect("ask to move");
    conn.flush().expect("flush");
    let is_there = |is: &x11rb::protocol::xproto::GetGeometryReply| {
        i32::from(is.x) == first.x + 500 && i32::from(is.y) == first.y + 300
    };
    assert!(poll_x_geometry(&conn, win, map_timeout(), is_there));
    comp.settle();
    let started = window();
    let outputs = OutputManagerClient::outputs(&comp.socket);
    let (home, others): (Vec<_>, Vec<_>) = outputs.into_iter().partition(|output| {
        let (left, top) = output.position;
        (left..left + 1280).contains(&started.x) && (top..top + 720).contains(&started.y)
    });
    let (left, top) = home[0].position;
    let menu = |x: i32, y: i32, of: Option<u32>| {
        let place = (i16::try_from(x).unwrap(), i16::try_from(y).unwrap());
        let menu = map_override_redirect_x11(&conn, &screen, place.0, place.1, 60, 40, of);
        let count = comp.xwayland_override_redirect().len();
        for _ in 0..200 {
            if comp.xwayland_override_redirect().len() > count {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        menu
    };
    let (x, y) = (started.x + 30, started.y + 60);
    let first = menu(x, y, Some(win));
    let second = menu(x + 60, y, Some(first));
    let tip = menu(left + 1240, top + 5, None);
    let larger = ConfigureWindowAux::new().width(50).height(90);
    conn.configure_window(first, &larger).expect("resize it");
    conn.flush().expect("flush");
    // Until it is drawn like that.
    std::thread::sleep(std::time::Duration::from_millis(500));
    let are_at = |expected: [(i32, i32); 3]| {
        let sizes = [(50, 90), (60, 40), (60, 40)];
        for ((menu, expected), size) in [first, second, tip].into_iter().zip(expected).zip(sizes) {
            let is = |at: &x11rb::protocol::xproto::GetGeometryReply| {
                (i32::from(at.x), i32::from(at.y)) == expected && (at.width, at.height) == size
            };
            assert!(
                poll_x_geometry(&conn, menu, map_timeout(), is),
                "{expected:?}"
            );
        }
        let mut shown = comp.xwayland_override_redirect();
        shown.sort_by_key(|popup| popup.position);
        let mut expected = expected;
        expected.sort_unstable();
        let shown: Vec<_> = shown.iter().map(|popup| popup.position).collect();
        assert_eq!(shown, expected, "drawn");
    };
    are_at([(x, y), (x + 60, y), (left + 1240, top + 5)]);
    let apply = |name: &str, change| {
        OutputManagerClient::apply(&comp.socket, name, change);
        comp.settle();
    };
    let beside_window = || {
        let (dx, dy) = (window().x - started.x, window().y - started.y);
        (x + dx, y + dy)
    };
    let mut locker = is_locked.then(|| SessionLockClient::spawn(&comp.socket));
    if let Some(locker) = &mut locker {
        locker.lock();
    }
    assert_eq!(comp.session_locked(), is_locked);
    apply(&others[0].name, OutputChange::Move(left - 1280, top - 300));
    let (x, y) = beside_window();
    assert_eq!(
        (window().x, window().y),
        (started.x - left + 1280, started.y - top + 300)
    );
    are_at([(x, y), (x + 60, y), (2520, 305)]);
    let moved = window();
    apply(&home[0].name, OutputChange::Resize(420, 340));
    assert_ne!(window(), moved, "it is brought in");
    let (x, y) = beside_window();
    are_at([(x, y), (x + 60, y), (1640, 305)]);
    // It is gone, and they are on the other one.
    apply(&home[0].name, OutputChange::Disable);
    if let Some(locker) = &mut locker {
        locker.unlock();
    }
    comp.settle();
    assert!(!comp.session_locked());
    let (x, y) = beside_window();
    assert!(x < 1280 && y < 720, "{x}, {y}");
    are_at([(x, y), (x + 60, y), (360, 5)]);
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

/// The pointer stays where it is on its output when that moves, whichever of them does and
/// although another one is where it was, or as near as it can if that is smaller. The bar is
/// told where it is.
// Mutation checks: leave it where it is in the layout; take the output that it is on once
// wlroots has moved it; go by the size that the output has by then; do not keep it on one that
// is smaller; do not tell where it is.
#[test]
fn the_pointer_follows_its_output() {
    let comp = spawn();
    let outputs = OutputManagerClient::outputs(&comp.socket);
    let at = |place| outputs.iter().find(|output| output.position == place);
    let left = &at((0, 0)).expect("they are in a row").name;
    let right = &at((1280, 0)).expect("they are in a row").name;
    let mut pointer = VirtualPointerClient::spawn(&comp.socket);
    let mut go = |(x, y): (i32, i32), (width, height)| {
        pointer.motion_absolute(f64::from(x), f64::from(y), width, height);
        pointer.frame();
        pointer.pump();
        comp.settle();
        assert_eq!(comp.cursor_position(), (f64::from(x), f64::from(y)));
    };
    let is_at = |(x, y): (i32, i32), case: &str| {
        comp.settle();
        let is = comp.cursor_position();
        assert_eq!(is, (f64::from(x), f64::from(y)), "{case}");
        assert_eq!(comp.snapshot().cursor_pos, Some((x, y)), "{case}: told");
    };
    let apply = |name: &str, change| OutputManagerClient::apply(&comp.socket, name, change);
    let (row, column) = ((2560, 720), (1280, 1440));
    // The other one goes above it, and back to its side.
    go((300, 200), row);
    apply(right, OutputChange::Move(0, -720));
    is_at((300, 920), "the other one goes above");
    apply(right, OutputChange::Move(1280, 720));
    is_at((300, 200), "and back");
    // Its own one goes above the other, and back.
    go((1580, 200), row);
    apply(right, OutputChange::Move(0, -720));
    is_at((300, 200), "its own goes above");
    go((310, 210), column);
    apply(right, OutputChange::Move(1280, 720));
    is_at((1590, 210), "its own goes back");
    // They change places.
    let swap = |left_x, right_x| {
        let places = [(&**left, (left_x, 0)), (&**right, (right_x, 0))];
        OutputManagerClient::insist(&comp.socket, &places);
    };
    swap(1280, 0);
    is_at((310, 210), "a swap");
    swap(0, 1280);
    is_at((1590, 210), "a swap back");
    // The other one gets smaller, and then its own.
    apply(left, OutputChange::Scale(2.0));
    is_at((950, 210), "the left one is smaller");
    apply(left, OutputChange::Scale(1.0));
    go((1100, 500), row);
    apply(left, OutputChange::Scale(2.0));
    is_at((639, 359), "its own is smaller");
    apply(left, OutputChange::Scale(1.0));
    is_at((639, 359), "its own is as large as before");
}

/// One that is switched on goes to where it was if nobody says where, and to 0,0 if a client
/// says so and nothing is there. A client may say that because it was not told of a place, so
/// it does not count if another one is there.
// Mutation checks: ignore 0,0 whenever nothing else moves; never ignore it.
#[test]
fn an_output_that_is_switched_on_goes_to_a_free_origin() {
    icedtea_harness::OUTPUTS.store(4, std::sync::atomic::Ordering::Relaxed);
    let comp = Compositor::spawn();
    let outputs = || {
        let mut all = OutputManagerClient::outputs(&comp.socket);
        all.sort_by(|a, b| a.name.cmp(&b.name));
        all
    };
    let names: Vec<String> = outputs().into_iter().map(|output| output.name).collect();
    let places = || -> Vec<_> { outputs().iter().map(|output| output.position).collect() };
    let have = |to: [(i32, i32); 4]| {
        let all: Vec<(&str, (i32, i32))> = names.iter().map(|name| &**name).zip(to).collect();
        OutputManagerClient::insist(&comp.socket, &all);
        assert_eq!(places(), to);
    };
    let last = |change| OutputManagerClient::apply(&comp.socket, &names[3], change);
    let corner = [(1280, 0), (0, 720), (1280, 720), (2560, 720)];
    have(corner);
    last(OutputChange::Disable);
    last(OutputChange::Enable);
    assert_eq!(places(), corner, "nobody says where");
    last(OutputChange::Disable);
    last(OutputChange::EnableAt(0, 0));
    assert_eq!(places(), [(1280, 0), (0, 720), (1280, 720), (0, 0)], "free");
    let row = [(0, 0), (1280, 0), (2560, 0), (3840, 0)];
    have(row);
    last(OutputChange::Disable);
    last(OutputChange::EnableAt(0, 0));
    assert_eq!(places(), row, "taken");
}

/// Nothing is shown on an output that is disabled, so the pointer does not get there, and
/// clients that take pictures do not see it. One that is only powered off can be powered on
/// by a client that comes later, which has to be told of it for that.
// Mutation checks: leave the disabled one in the layout; take the other one out as well.
#[test]
fn the_pointer_does_not_get_to_an_output_that_is_disabled() {
    let comp = spawn();
    let outputs = OutputManagerClient::outputs(&comp.socket);
    let right = outputs.iter().find(|output| output.position == (1280, 0));
    let right = &right.expect("they are in a row").name;
    let pictures = || ScreencopyClient::spawn(&comp.socket).capture_all().len();
    let mut pointer = VirtualPointerClient::spawn(&comp.socket);
    let mut goes_to = |x: f64| {
        pointer.motion_absolute(x, 200.0, 2560, 720);
        pointer.frame();
        pointer.pump();
        comp.settle();
        comp.cursor_position().0
    };
    for _ in 0..2 {
        assert_eq!(goes_to(1900.0), 1900.0);
        assert_eq!(pictures(), 2);
        OutputManagerClient::apply(&comp.socket, right, OutputChange::Disable);
        let x = goes_to(1900.0);
        assert!(x < 1280.0, "{x}");
        assert_eq!(pictures(), 1);
        OutputManagerClient::apply(&comp.socket, right, OutputChange::Enable);
    }
    assert_eq!(OutputManagerClient::outputs(&comp.socket), outputs);
    OutputPowerClient::spawn(&comp.socket, right).set(false);
    comp.settle();
    OutputPowerClient::spawn(&comp.socket, right).set(true);
    comp.settle();
    assert_eq!(OutputManagerClient::outputs(&comp.socket), outputs);
}

/// The layout has both outputs, where they are now, and the windows as they are stacked, which
/// a focus changes.
// Mutation check: give the first output alone; give the windows by id; tell each time that the
// outputs are fitted, or never.
#[test]
fn the_screen_layout_is_that_of_both_outputs() {
    let comp = spawn();
    let first = TestClient::map_toplevel(&comp.socket, "first.app", "First");
    let second = TestClient::map_toplevel(&comp.socket, "second.app", "Second");
    comp.settle();
    let layout = || {
        let (reply, answer) = crossbeam_channel::bounded(1);
        comp.send(DbCommand::ScreenLayout { reply });
        let limit = std::time::Duration::from_secs(20);
        answer.recv_timeout(limit).expect("an answer")
    };
    let id = |app: &str| {
        let windows = comp.snapshot().windows;
        windows.iter().find(|w| w.app_id == app).expect("gone").id
    };
    let (one, two) = (id("first.app"), id("second.app"));
    let found = layout();
    let [left, right] = found.screens[..] else {
        panic!("two outputs: {found:?}");
    };
    assert_eq!((left.x + left.width, left.y), (right.x, right.y));
    assert_eq!(found.stack, [one, two]);

    let told = || {
        let events = comp.events.try_iter();
        events
            .filter(|it| it.event == Event::ScreensChanged)
            .count()
    };
    assert!(told() > 0, "as they came");
    comp.send(DbCommand::Focus(one));
    comp.settle();
    assert_eq!(told(), 0, "they are as they were");
    let outputs = OutputManagerClient::outputs(&comp.socket);
    let last = outputs.iter().max_by_key(|output| output.position.0);
    let place = OutputChange::Move(right.x, 100);
    OutputManagerClient::apply(&comp.socket, &last.expect("two").name, place);
    comp.settle();
    let found = layout();
    assert_eq!(found.stack, [two, one]);
    assert_eq!(found.screens[1].y, 100);
    assert!(told() > 0, "one has moved");
    // Everything is fitted anew, to the same screens.
    OutputManagerClient::apply(
        &comp.socket,
        &last.expect("two").name,
        OutputChange::TurnAround,
    );
    comp.settle();
    assert_eq!(told(), 0, "it is where it was");
    OutputManagerClient::apply(
        &comp.socket,
        &last.expect("two").name,
        OutputChange::Disable,
    );
    comp.settle();
    assert_eq!(layout().screens, [left], "the other is off");
    assert!(told() > 0, "one is off");
    first.detach();
    second.detach();
}

/// Any panel's menu closes as the panel has to go to another output, and as it comes back from
/// there: it was placed for the one that it leaves. The window has the keyboard then.
// Mutation checks: leave them open; close them only as it goes, or only as it comes back.
#[test]
fn a_panels_menu_closes_as_the_panel_goes_to_another_output() {
    let comp = spawn();
    let mut pointer = VirtualPointerClient::spawn(&comp.socket);
    let _keyboard = VirtualKeyboardClient::spawn(&comp.socket);
    let mut panel = TestClient::map_layer_panel(&comp.socket, 28);
    let mut window = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    assert!(window.wait_until(TestClient::toplevel_has_keyboard));
    let on = || {
        let all = OutputManagerClient::outputs(&comp.socket).into_iter();
        let mut on: Vec<_> = all.filter(|output| output.enabled).collect();
        on.sort_by_key(|output| output.position.0);
        on
    };
    // Returns the output whose panel was clicked.
    let mut open = |panel: &mut icedtea_harness::LayerPanelClient| {
        let on = on();
        let width = 1280 * on.len() as u32;
        for output in &on {
            let clicks = panel.pointer_buttons().len();
            let x = output.position.0 - on[0].position.0 + 40;
            pointer.motion_absolute(f64::from(x), 14.0, width, 720);
            pointer.frame();
            for is_pressed in [true, false] {
                pointer.button(0x110, is_pressed);
                pointer.frame();
            }
            pointer.pump();
            comp.settle();
            panel.pump();
            if panel.pointer_buttons().len() == clicks + 2 {
                let serial = panel.last_pointer_serial().expect("of the click");
                panel.open_popup(PopupSpec::new(64, 48).reactive(true).grab(serial));
                assert!(panel.wait_until(|it| it.popup_has_keyboard()));
                return output.name.clone();
            }
        }
        panic!("the panel is on none of {on:?}");
    };
    let home = open(&mut panel);
    let mut dismissed = 0;
    for change in [OutputChange::Disable, OutputChange::Enable] {
        assert!(window.wait_until(|it| !it.toplevel_has_keyboard()));
        assert_eq!(comp.popups_dismissed(), dismissed);
        OutputManagerClient::apply(&comp.socket, &home, change);
        comp.settle();
        dismissed += 1;
        assert_eq!(comp.popups_dismissed(), dismissed, "{change:?}");
        assert!(panel.wait_until(|it| it.popup_done()));
        assert!(window.wait_until(TestClient::toplevel_has_keyboard));
        panel.destroy_popup();
        let is_home = open(&mut panel) == home;
        assert_eq!(is_home, matches!(change, OutputChange::Enable));
    }
    // One that only goes on or off beside it does not matter.
    let other = on().into_iter().find(|output| output.name != home);
    let other = other.expect("two").name;
    for change in [OutputChange::Disable, OutputChange::Enable] {
        OutputManagerClient::apply(&comp.socket, &other, change);
        comp.settle();
        assert_eq!(
            comp.popups_dismissed(),
            dismissed,
            "{change:?} of the other"
        );
    }
    window.detach();
}

/// A window that opens on an output with another scale draws for that only then. The size that it
/// chooses next is its own, and it keeps that on each output. A terminal has its own again as it is
/// back.
// Mutation checks: tell it what it was given; have a larger one be its answer; leave it at what a
// terminal makes of its size on the other output.
#[test]
fn a_window_keeps_its_size_between_two_scales() {
    let comp = spawn();
    let outputs = OutputManagerClient::outputs(&comp.socket);
    let right = outputs.iter().find(|output| output.position == (1280, 0));
    let right = &right.expect("they are in a row").name;
    OutputManagerClient::apply(&comp.socket, right, OutputChange::Scale(1.5));
    comp.settle();
    let mut pointer = VirtualPointerClient::spawn(&comp.socket);
    let mut go = |(x, y): (i32, i32), button: Option<bool>| {
        pointer.motion_absolute(f64::from(x), f64::from(y), 1280 + 853, 720);
        pointer.frame();
        if let Some(is_down) = button {
            pointer.button(0x110, is_down);
            pointer.frame();
        }
        pointer.pump();
        comp.settle();
    };
    let frame = |app: &str| {
        let windows = comp.snapshot().windows;
        let window = windows.iter().find(|w| w.app_id == app);
        window.expect("no such window").geometry
    };
    let content = |app: &str| {
        let is = frame(app);
        let bar = icedtea_compositor::decoration::TITLE_BAR_HEIGHT;
        (is.width, is.height - bar)
    };
    go((1700, 300), None);

    let mut window = Terminal::map(&comp, "grows", NO_CELL);
    window.resize((300, 200));
    window.answer(&comp, false);
    assert!(window.preferred() > 1.4, "control: {}", window.preferred());
    window.answer(&comp, true);
    comp.pass(100);
    window.resize((500, 400));
    let heard = window.client.sizes().len();
    window.answer(&comp, true);
    assert_eq!(content("grows"), (500, 400));
    let terminal = Terminal::open(&comp, "cells", CELL, (420, 300));
    window.answer(&comp, true);

    let mut both = [("grows", window), ("cells", terminal)];
    let mut take = |(app, client): &mut (&str, Terminal), by: (i32, i32)| {
        let at = frame(app);
        let bar = (at.x + 100, at.y + 10);
        let to = (bar.0 + by.0, bar.1 + by.1);
        go(bar, Some(true));
        go(to, None);
        go(to, Some(false));
        client.answer(&comp, true);
        assert_eq!((frame(app).x, frame(app).y), (at.x + by.0, at.y + by.1));
    };
    // The upper one first. At the top edge they would be snapped.
    both.reverse();
    for it in &mut both {
        let at = frame(it.0);
        take(it, (1400 - at.x, 40 - at.y));
    }
    let apps = ["grows", "cells"];
    let before = apps.map(content);
    let mut between = None;
    for round in 0..5 {
        for (is_left, by) in [(true, (-1000, 0)), (false, (1000, 0))] {
            both.reverse();
            for it in &mut both {
                take(it, by);
                assert_eq!(it.1.scale < 1.2, is_left, "control: {}", it.0);
            }
            let is = apps.map(content);
            assert_eq!(is[0], (500, 400), "{round}");
            if is_left {
                assert_eq!(*between.get_or_insert(is), is, "{round}");
            } else {
                assert_eq!(is, before, "{round}");
            }
        }
    }
    both.sort_by_key(|(app, _)| *app != "grows");
    let [(_, window), (_, terminal)] = both;
    let told = &window.client.sizes()[heard..];
    assert!(told.iter().all(|size| *size == (500, 400)), "{told:?}");
    window.client.detach();
    terminal.client.detach();
}

/// The graphics card refuses a frame, which it does while it is busy, and nothing else changes on
/// the screen: what is new there is on it once it can be.
// Mutation checks: do not try again; try only once.
#[test]
fn a_frame_that_fails_is_tried_again() {
    use std::time::Duration;
    icedtea_harness::OUTPUTS.store(2, std::sync::atomic::Ordering::Relaxed);
    let stuck = std::sync::Arc::<std::sync::Mutex<Option<String>>>::default();
    let hook = stuck.clone();
    let comp = Compositor::spawn_with(move |state| state.stuck_output_for_test = hook);
    let mut client = TestClient::map_toplevel(&comp.socket, "a.app", "A");
    let size = (200, 100);
    client.draw_and_ask(size);
    assert!(client.is_shown_within(Duration::from_secs(5)), "control");
    // Whatever else was to be painted is.
    std::thread::sleep(Duration::from_millis(300));

    let outputs = OutputManagerClient::outputs(&comp.socket);
    let on = outputs.iter().find(|output| output.position == (0, 0));
    *stuck.lock().expect("stuck") = Some(on.expect("the first").name.clone());
    client.draw_and_ask(size);
    let is_shown = client.is_shown_within(Duration::from_millis(400));
    assert!(!is_shown, "control");
    *stuck.lock().expect("stuck") = None;
    let is_shown = client.is_shown_within(Duration::from_secs(3));
    assert!(is_shown, "the old picture stays");
}
