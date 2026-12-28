//! Windows whose clients draw the title bar themselves have none of ours, and are moved, resized
//! and snapped all the same.

#[allow(dead_code)]
#[path = "support/desk.rs"]
mod desk;

use desk::*;
use icedtea_compositor::dbus::DbCommand;
use icedtea_harness::{Ask, ResizeEdge, TestClient};

const TITLE_BAR: i32 = icedtea_compositor::decoration::TITLE_BAR_HEIGHT;
/// Of `xdg_toplevel.state`.
const TILED: [u32; 4] = [5, 6, 7, 8];
const SHADOW: i32 = 20;
const KEY_ESC: u32 = 1;

impl Desk {
    fn map_own(&mut self, app_id: &str, shadow: i32) -> TestClient {
        let socket = &self.comp.socket;
        let window = TestClient::map_toplevel_with_own_bar(socket, app_id, app_id, shadow);
        self.comp.settle();
        window
    }

    /// Whether the client of the window has all of the frame, or leaves room for our title bar.
    fn has_own_bar(&self, client: &mut TestClient, app_id: &str) -> bool {
        self.comp.settle();
        client.pump();
        let frame = self.frame(app_id);
        let (width, height) = client.last_configure().expect("a size");
        assert_eq!(width, frame.width);
        assert!([0, TITLE_BAR].contains(&(frame.height - height)));
        height == frame.height
    }
}

/// Whoever asks for our title bar has it, or leaves it to us. Whoever draws its own does not, also
/// if it says nothing: a GTK program with a header bar does not know of ours.
// Mutation checks: take silence for a wish for ours, before it maps and after; give ours to one that asks for its own; none
// to one that leaves it to us.
#[test]
fn each_window_has_one_title_bar() {
    let mut desk = Desk::new();
    let ask = |ours| [Ask::TitleBar(ours)];
    let socket = desk.comp.socket.clone();
    let asking =
        |app_id: &str, ours| TestClient::map_toplevel_asking(&socket, app_id, &ask(ours), &[]);
    let mut silent = desk.map_own("org.silent", 0);
    let mut own = asking("own", Some(false));
    let mut ours = asking("ours", Some(true));
    let mut either = asking("org.gtk.either", None);
    let mut open = desk.map("open");
    for (client, app_id, is_own) in [
        (&mut silent, "org.silent", true),
        (&mut own, "own", true),
        (&mut ours, "ours", false),
        (&mut either, "org.gtk.either", false),
        (&mut open, "open", false),
    ] {
        assert_eq!(desk.has_own_bar(client, app_id), is_own, "{app_id}");
    }
    for client in [silent, own, ours, either, open] {
        client.detach();
    }
}

/// A window may change its mind at any time, and one that becomes frameless says so by saying
/// nothing any more. The frame stays as it is.
// Mutation checks: do not look whether the object is still there; look before the window maps
// only; have the client keep its size.
#[test]
fn a_window_that_changes_its_mind_has_one_title_bar_still() {
    let mut desk = Desk::new();
    let mut client = desk.map("a.app");
    let frame = desk.frame("a.app");
    for (ours, is_own) in [
        (Some(false), true),
        (Some(true), false),
        (Some(false), true),
        (None, false),
    ] {
        client.ask_title_bar(ours);
        assert_eq!(desk.has_own_bar(&mut client, "a.app"), is_own, "{ours:?}");
        client.redraw();
        desk.settle();
        assert_eq!(desk.frame("a.app"), frame, "{ours:?}");
    }
    client.drop_decoration();
    assert!(desk.has_own_bar(&mut client, "a.app"));
    client.redraw();
    desk.settle();
    assert_eq!(desk.frame("a.app"), frame);
    client.detach();
}

/// The top right corner of a client's own title bar is the client's: ours would close the window
/// there.
// Mutation check: let a press there do what our buttons do.
#[test]
fn a_press_on_its_own_title_bar_is_the_clients() {
    let mut desk = Desk::new();
    let mut client = desk.map_own("own", 0);
    let id = desk.id("own");
    let at = desk.frame("own");
    for from_right in [10, 50, 90] {
        desk.go((at.x + at.width - from_right, at.y + 10));
        desk.button(LEFT, true);
        desk.button(LEFT, false);
    }
    // Nor does it take the window along, unless the client asks for that.
    desk.drag((at.x + 100, at.y + 10), (80, 80));
    client.pump();
    assert!(!client.closed());
    assert_eq!(client.pointer_buttons().len(), 8);
    let now = desk.window("own");
    assert_eq!((now.id, now.geometry), (id, at));
    assert!(!now.maximized && !now.minimized);
    client.detach();
}

/// Its own title bar takes the window along if the client asks for it, and its own edges in its
/// shadow resize it, outside the frame. What is below the shadow notices nothing.
// Mutation checks: go by the frame for the press; go by where the pointer is when it asks, or take
// that for where it was pressed; have our own edges above the client's.
#[test]
fn a_client_moves_and_resizes_by_what_it_draws() {
    let mut desk = Desk::new();
    let below = desk.map("below");
    desk.place("below", (500, 250));
    let mut own = desk.map_own("own", SHADOW);
    let id = desk.id("own");
    let was = desk.frame("own");
    desk.go((was.x + 100, was.y + 10));
    desk.button(LEFT, true);
    own.pump();
    own.request_move(own.last_pointer_serial().expect("a press"));
    desk.go((was.x + 160, was.y + 60));
    desk.button(LEFT, false);
    let at = desk.frame("own");
    assert_eq!((at.x, at.y), (was.x + 60, was.y + 50));

    // It asks once it is dragged, and the pointer may be off it by then.
    desk.go((at.x + 100, at.y + 10));
    desk.button(LEFT, true);
    own.pump();
    let serial = own.last_pointer_serial().expect("a press");
    desk.go((at.x + 110, 1));
    own.request_move(serial);
    desk.go((at.x + 100, at.y + 30));
    desk.button(LEFT, false);
    let lower = desk.frame("own");
    // The pointer's place is rounded.
    let (right, down) = (lower.x - at.x, lower.y - at.y - 20);
    assert!(right.abs() <= 1 && down.abs() <= 1, "{at:?} to {lower:?}");
    let at = lower;

    // On the title bar of the one below, where there is a button of it.
    desk.send(DbCommand::Focus(desk.id("below")));
    let to = desk.frame("below");
    let button = (to.x + to.width - 10, to.y + 10);
    desk.send(DbCommand::Focus(id));
    let edge = (at.x + at.width + 3, at.y + 250);
    desk.go(edge);
    assert_eq!(desk.comp.cursor_shape(), "Default", "the client's own");
    assert!(edge.0 > to.x && edge.1 > to.y, "control: above the other");
    desk.button(LEFT, true);
    assert!(desk.window("own").focused, "not the one below");
    own.pump();
    let serial = own.last_pointer_serial().expect("a press");
    own.request_resize(serial, ResizeEdge::Right);
    desk.go((edge.0 + 60, edge.1));
    desk.button(LEFT, false);
    let wider = rectangle(at.x, at.y, at.width + 60, at.height);
    assert_eq!(desk.frame("own"), wider);
    own.redraw();
    desk.settle();
    assert_eq!(desk.frame("own"), wider, "without its shadow");

    // The shadow over a button of the other one.
    desk.go((button.0, button.1 + 200));
    desk.button(LEFT, true);
    desk.button(LEFT, false);
    assert!(desk.window("below").focused, "control");
    desk.send(DbCommand::Focus(id));
    let own_at = desk.frame("own");
    let by = (
        button.0 - 10 - (own_at.x + own_at.width),
        button.1 - 100 - own_at.y,
    );
    let grab = (own_at.x + 100, own_at.y + 10);
    desk.go(grab);
    desk.button(LEFT, true);
    own.pump();
    own.request_move(own.last_pointer_serial().expect("a press"));
    desk.go((grab.0 + by.0, grab.1 + by.1));
    desk.button(LEFT, false);
    let now = desk.frame("own");
    assert!((now.x + now.width..now.x + now.width + SHADOW).contains(&button.0));
    desk.go(button);
    desk.button(LEFT, true);
    desk.button(LEFT, false);
    assert!(desk.window("own").focused);
    let mut below = below;
    below.pump();
    assert!(!below.closed(), "its button is below the shadow");
    below.detach();
    own.detach();
}

/// A client that draws no edges has ours, whoever draws the title bar.
// Mutation checks: leave them out for a window without our title bar; keep them for one that
// fills the screen.
#[test]
fn a_window_with_its_own_title_bar_has_our_edges() {
    let mut desk = Desk::new();
    let mut client = desk.map_own("own", 0);
    client.request_maximize(true);
    desk.settle();
    let at = desk.frame("own");
    for (spot, _) in spots(at) {
        desk.go(spot);
        assert_eq!(desk.comp.cursor_shape(), "Default", "{spot:?}");
    }
    client.request_maximize(false);
    desk.settle();
    let was = desk.frame("own");
    desk.go((was.x + 100, was.y + 10));
    desk.button(LEFT, true);
    client.pump();
    client.request_move(client.last_pointer_serial().expect("a press"));
    desk.go((400, 160));
    desk.button(LEFT, false);
    for (spot, shape) in spots(desk.frame("own")) {
        desk.go(spot);
        assert_eq!(desk.comp.cursor_shape(), shape);
    }
    let at = desk.frame("own");
    desk.drag((at.x - 2, at.y - 2), (-30, -40));
    let larger = rectangle(at.x - 30, at.y - 40, at.width + 30, at.height + 40);
    assert_eq!(desk.frame("own"), larger);
    client.detach();
}

/// A snapped window is told which of its edges lie against the screen's, so that it leaves its
/// shadow out there. One that fills the screen knows it by that.
// Mutation checks: name the free edges instead; tell nothing; tell it while it is fullscreen.
#[test]
fn a_snapped_window_is_told_of_the_edges_of_the_screen() {
    let mut desk = Desk::new();
    let mut client = desk.map_own("own", SHADOW);
    let id = desk.id("own");
    let tiled = |desk: &mut Desk, client: &mut TestClient| {
        desk.settle();
        client.pump();
        let states = client.states().iter().copied();
        states.filter(|it| TILED.contains(it)).collect::<Vec<_>>()
    };
    assert_eq!(tiled(&mut desk, &mut client), [0; 0]);
    let move_to = |desk: &mut Desk, client: &mut TestClient, to| {
        let at = desk.frame("own");
        desk.go((at.x + 100, at.y + 10));
        desk.button(LEFT, true);
        client.pump();
        client.request_move(client.last_pointer_serial().expect("a press"));
        desk.go((400, 300));
        desk.go(to);
        desk.button(LEFT, false);
        client.redraw();
    };
    move_to(&mut desk, &mut client, (2, 350));
    let snapped = desk.frame("own");
    assert!(snapped.height > desk.size.1 / 2, "control: {snapped:?}");
    let mut left = tiled(&mut desk, &mut client);
    left.sort_unstable();
    assert_eq!(left, [5, 7, 8], "left, top and bottom");
    desk.send(DbCommand::Fullscreen(id, true));
    assert_eq!(tiled(&mut desk, &mut client), [0; 0], "fullscreen");
    desk.send(DbCommand::Fullscreen(id, false));
    client.redraw();
    assert_eq!(tiled(&mut desk, &mut client).len(), 3);
    desk.send(DbCommand::Maximize(id, true));
    assert_eq!(tiled(&mut desk, &mut client), [0; 0], "maximized");
    desk.send(DbCommand::Maximize(id, false));
    client.redraw();
    move_to(&mut desk, &mut client, (500, 300));
    assert_eq!(tiled(&mut desk, &mut client), [0; 0], "it floats");
    client.detach();
}

/// A client that draws its own buttons shows none for what we do not hear of.
// Mutation check: do not tell.
#[test]
fn a_client_is_told_what_its_buttons_can_do() {
    let mut desk = Desk::new();
    let mut client = desk.map_own("own", 0);
    client.pump();
    // All but a menu.
    assert_eq!(client.wm_capabilities(), Some(&[2, 3, 4][..]));
    client.detach();
}

/// One press is good for a move or a resize, and not for both: what has hold of the window ends
/// with the release.
// Mutation checks: take the second request as well, whichever it is.
#[test]
fn a_window_is_let_go_of_whatever_its_client_asks_for() {
    let mut desk = Desk::new();
    let mut client = desk.map_own("own", 0);
    let mut wanted = desk.frame("own");
    for moves_first in [true, false] {
        let at = (wanted.x + 100, wanted.y + 10);
        desk.go(at);
        desk.button(LEFT, true);
        client.pump();
        let serial = client.last_pointer_serial().expect("a press");
        if moves_first {
            client.request_move(serial);
            client.request_resize(serial, ResizeEdge::Right);
            (wanted.x, wanted.y) = (wanted.x + 50, wanted.y + 40);
        } else {
            client.request_resize(serial, ResizeEdge::Right);
            client.request_move(serial);
            wanted.width += 50;
        }
        desk.go((at.0 + 50, at.1 + 40));
        desk.button(LEFT, false);
        desk.go((at.0 + 90, at.1 + 90));
        assert_eq!(desk.frame("own"), wanted, "moves first: {moves_first}");
        // Whatever is still held would go by the next press.
        desk.button(LEFT, true);
        desk.button(LEFT, false);
        desk.go((at.0 + 10, at.1 + 10));
        assert_eq!(desk.frame("own"), wanted, "moves first: {moves_first}");
        client.redraw();
        desk.settle();
    }
    client.detach();
}

/// A press on our title bar or an edge of ours is none of the client's, which may not ask for
/// anything by it, not even once the title bar or the edge let the window go.
// Mutation checks: take the press on the title bar for the client's; take that on an edge for it.
#[test]
fn a_client_cannot_move_by_a_press_that_is_ours() {
    let mut desk = Desk::new();
    let mut client = desk.map("ours");
    desk.place("ours", (300, 200));
    let mut keyboard = desk.comp.keyboard();
    let was = desk.frame("ours");
    let inside = (was.x + 100, was.y + 100);
    let maximize = (was.x + was.width - 50, was.y + 10);
    for (at, is_maximized) in [
        ((was.x + 100, was.y + 10), false),
        ((was.x + was.width + 1, was.y + 150), false),
        (maximize, true),
    ] {
        // It has a serial, as it is told of this one.
        desk.go(inside);
        desk.button(LEFT, true);
        client.pump();
        let serial = client.last_pointer_serial().expect("a press");
        desk.button(LEFT, false);
        desk.go(at);
        desk.button(LEFT, true);
        // Escape has the window as it was, with the button still held.
        keyboard.key_press(KEY_ESC);
        desk.settle();
        client.request_move(serial);
        client.request_resize(serial, ResizeEdge::Left);
        desk.go((at.0 + 60, at.1 + 60));
        let now = desk.window("ours");
        assert_eq!(now.maximized, is_maximized, "{at:?}");
        if !is_maximized {
            assert_eq!(now.geometry, was, "{at:?}");
        }
        desk.button(LEFT, false);
    }
    client.detach();
}

/// A window that said nothing may come back with the object to speak of its title bar. Then it
/// leaves that to us, as one that has it from the start; one that said that it has its own still
/// does.
// Mutation checks: go by whether there was a window; forget what was said as it unmaps.
#[test]
fn a_window_that_comes_back_leaves_its_title_bar_to_us() {
    let mut desk = Desk::new();
    let mut client = desk.map("a.app");
    client.drop_decoration();
    assert!(desk.has_own_bar(&mut client, "a.app"), "control");
    client.unmap();
    client.open_decoration();
    client.remap();
    assert!(!desk.has_own_bar(&mut client, "a.app"), "it is ours");
    client.ask_title_bar(Some(false));
    assert!(desk.has_own_bar(&mut client, "a.app"));
    client.unmap();
    client.remap();
    assert!(desk.has_own_bar(&mut client, "a.app"), "it said so");
    client.detach();
}

/// GTK knows the KDE protocol alone. Where a client speaks both, xdg-decoration counts.
// Mutation checks: do not hear of it; let it win over xdg-decoration; do not go by it again once
// that is gone.
#[test]
fn a_gtk_window_leaves_its_title_bar_to_us() {
    const CLIENT: u32 = 1;
    const SERVER: u32 = 2;
    let mut desk = Desk::new();
    let mut client = desk.map_own("own", 0);
    assert!(desk.has_own_bar(&mut client, "own"), "control");
    let kde = client.open_kde_decoration();
    assert!(!desk.has_own_bar(&mut client, "own"), "the default");
    for (mode, is_own) in [(CLIENT, true), (SERVER, false)] {
        kde.request_mode(mode);
        client.pump();
        assert_eq!(desk.has_own_bar(&mut client, "own"), is_own, "{mode}");
    }
    kde.release();
    client.pump();
    assert!(desk.has_own_bar(&mut client, "own"), "it said no more");

    let mut both = desk.map("both");
    let kde = both.open_kde_decoration();
    kde.request_mode(CLIENT);
    both.pump();
    assert!(!desk.has_own_bar(&mut both, "both"));
    both.drop_decoration();
    assert!(desk.has_own_bar(&mut both, "both"), "by the other one");
    for client in [client, both] {
        client.detach();
    }
}

/// The button to minimize in a client's own title bar does so.
#[test]
fn a_client_minimizes_itself() {
    let mut desk = Desk::new();
    let mut client = desk.map_own("own", 0);
    client.request_minimize();
    desk.settle();
    assert!(desk.window("own").minimized);
    let id = desk.id("own");
    desk.send(DbCommand::Focus(id));
    assert!(!desk.window("own").minimized);
    client.detach();
}

/// A window that comes back and says at once who sees to its title bar is told that, and nothing
/// else before.
// Mutation check: keep what was said by an object that is gone.
#[test]
fn a_window_that_comes_back_is_told_what_it_asks_for() {
    let mut desk = Desk::new();
    let mut client = desk.map("a.app");
    for (ours, mode) in [(Some(false), 1), (Some(true), 2), (None, 2)] {
        client.drop_decoration();
        assert!(desk.has_own_bar(&mut client, "a.app"), "control");
        client.unmap();
        let told = client.decoration_modes().len();
        client.open_decoration_asking(ours);
        client.remap();
        let is_own = desk.has_own_bar(&mut client, "a.app");
        assert_eq!(is_own, mode == 1, "{ours:?}");
        let told = &client.decoration_modes()[told..];
        assert!(!told.is_empty(), "{ours:?}");
        assert!(told.iter().all(|it| *it == mode), "{ours:?}: {told:?}");
    }
    client.detach();
}

/// A window that hides while it is dragged is let go of, also if another one has the focus by
/// then, and comes back to where it was.
// Mutation check: do not look at the grab in `sync_window_to_scene`.
#[test]
fn a_window_that_hides_while_it_is_dragged_is_let_go_of() {
    for hides in [false, true] {
        let mut desk = Desk::new();
        let mut client = desk.map("a.app");
        let was = desk.frame("a.app");
        let at = (was.x + 100, was.y + 10);
        desk.go(at);
        desk.button(LEFT, true);
        desk.go((at.0 + 50, at.1 + 50));
        let other = desk.map("b.app");
        client.pump();
        if hides {
            client.unmap();
            desk.settle();
            client.remap();
        }
        desk.go((at.0 + 90, at.1 + 80));
        desk.button(LEFT, false);
        let is = desk.frame("a.app");
        let by = if hides { (0, 0) } else { (90, 80) };
        assert_eq!((is.x - was.x, is.y - was.y), by, "hides: {hides}");
        client.detach();
        other.detach();
    }
}

/// One that was maximized until it was dragged is where it floated before.
// Mutation check: do not let go of it first in `discard_state`.
#[test]
fn a_maximized_window_that_hides_while_it_is_dragged_is_not_maximized_again() {
    let mut desk = Desk::new();
    let mut client = desk.map("a.app");
    let was = desk.frame("a.app");
    let id = desk.id("a.app");
    desk.send(DbCommand::Maximize(id, true));
    client.redraw();
    let at = desk.frame("a.app");
    let at = (at.x + 100, at.y + 10);
    desk.go(at);
    desk.button(LEFT, true);
    desk.go((at.0 + 50, at.1 + 50));
    assert!(
        !desk.window("a.app").maximized,
        "control: it is dragged off"
    );
    client.redraw();
    desk.settle();
    client.pump();
    client.unmap();
    desk.settle();
    client.commit();
    desk.settle();
    client.redraw();
    desk.go((at.0 + 90, at.1 + 80));
    desk.button(LEFT, false);
    let is = desk.window("a.app");
    assert_eq!((is.geometry, is.maximized), (was, false));
    client.detach();
}

/// What a hidden window says of its title bar by the KDE protocol counts when it is back. That it
/// was minimized, or asked to be while hidden, does not: it opens as any other.
// Mutation check: do not have the word of a hidden window.
#[test]
fn a_hidden_window_comes_back_with_the_title_bar_it_asked_for_and_not_minimized() {
    for (mode, is_own) in [(1, true), (2, false)] {
        let mut desk = Desk::new();
        let mut client = desk.map_own("own", 0);
        let other = desk.map("b.app");
        let kde = client.open_kde_decoration();
        kde.request_mode(3 - mode);
        client.pump();
        assert_eq!(desk.has_own_bar(&mut client, "own"), !is_own, "control");
        client.unmap();
        desk.settle();
        kde.request_mode(mode);
        client.request_minimize();
        desk.settle();
        client.remap();
        desk.settle();
        assert_eq!(desk.has_own_bar(&mut client, "own"), is_own, "{mode}");
        let is = desk.window("own");
        assert!(
            !is.minimized && is.focused,
            "{mode}: asked for while hidden"
        );

        client.request_minimize();
        desk.settle();
        assert!(desk.window("own").minimized && desk.window("b.app").focused);
        client.unmap();
        desk.settle();
        client.remap();
        desk.settle();
        let is = desk.window("own");
        assert!(!is.minimized && is.focused, "{mode}: minimized before");
        client.detach();
        other.detach();
    }
}

/// Its shadow is no part of the window, also if it draws only after it has said how large that is.
// Mutation checks: take the shadow for a part of the window; go by what wlroots makes of it.
#[test]
fn a_window_with_a_shadow_may_draw_later_than_it_answers() {
    let mut desk = Desk::new();
    let mut own = desk.map_own("own", SHADOW);
    own.answer_later();
    let at = desk.frame("own");
    let size = (at.width - 200, at.height - 200);
    own.draw(size);
    desk.settle();
    // Each time once more before it draws, the other way.
    for steps in [&[(60, 40)][..], &[(-50, -30)], &[(-60, -40), (90, 70)]] {
        let mut told = None;
        for by in steps {
            let was = desk.frame("own");
            let corner = (was.x + was.width + 3, was.y + was.height + 3);
            desk.go(corner);
            desk.button(LEFT, true);
            own.pump();
            let serial = own.last_pointer_serial().expect("a press");
            own.request_resize(serial, ResizeEdge::BottomRight);
            desk.settle();
            desk.go((corner.0 + by.0, corner.1 + by.1));
            desk.button(LEFT, false);
            let is = desk.frame("own");
            assert_eq!(
                (is.width - was.width, is.height - was.height),
                *by,
                "control"
            );
            own.pump();
            let size = own.last_configure().expect("a size");
            while own.ack_next() > 0 {}
            own.set_window_geometry((SHADOW, SHADOW), size);
            own.commit();
            own.pump();
            desk.settle();
            told = Some(size);
        }
        let (w, h) = told.expect("a size");
        own.attach_pattern_buffer(w + 2 * SHADOW, h + 2 * SHADOW, |_, _| 0);
        own.commit();
        own.pump();
        desk.settle();
        assert_eq!(desk.frame("own"), rectangle(at.x, at.y, w, h), "{steps:?}");
    }
    own.detach();
}
