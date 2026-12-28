//! Resizing a window that has our title bar, by its edges: a real pointer on a real compositor.

#[path = "support/desk.rs"]
mod desk;
#[path = "support/terminal.rs"]
mod terminal;
#[allow(dead_code)]
#[path = "support/x11.rs"]
mod x11;

use desk::*;
use icedtea_compositor::dbus::DbCommand;
use icedtea_contract::Rectangle;
use icedtea_harness::{
    OutputChange, OutputManagerClient, PopupAnchor, PopupGravity, PopupSpec, ScreencopyClient,
    SessionLockClient, TestClient, VirtualKeyboardClient,
};
use terminal::{CELL, NO_CELL, Terminal};
use x11::*;
use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::ConnectionExt as _;

const RIGHT: u32 = 0x111;
const MIDDLE: u32 = 0x112;
const KEY_ESC: u32 = 1;
const TITLE_BAR: i32 = icedtea_compositor::decoration::TITLE_BAR_HEIGHT;

/// Each side and corner takes the window along by its own edges, and shows so in the cursor from
/// before it is pressed until it is let go of. The client gets none of it but the new size.
/// Escape has the window as it was. The right and the middle button do nothing.
// Mutation checks: swap two edges, or two cursors; leave the cursor to the focus change that comes
// with leaving a client; leave it as the pointer goes on; take the right button; do not cancel;
// show it to one who has hold of something else; do not look again as another button is let go of.
#[test]
fn every_side_and_corner_resizes_the_window() {
    let mut desk = Desk::new();
    let mut keyboard = VirtualKeyboardClient::spawn(&desk.comp.socket);
    let mut client = desk.map("a.app");
    desk.place("a.app", (300, 150));
    let inside = |at: Rectangle| (at.x + at.width / 2, at.y + at.height / 2);
    // What a client has hold of goes on over an edge.
    let at = desk.frame("a.app");
    desk.go(inside(at));
    desk.button(LEFT, true);
    desk.go(spots(at)[3].0);
    assert_eq!(desk.comp.cursor_shape(), "Default", "held by the client");
    desk.button(LEFT, false);
    assert_eq!(desk.comp.cursor_shape(), "EResize", "let go of on an edge");
    assert_eq!(desk.frame("a.app"), at);
    for spot in 0..8 {
        let before = desk.frame("a.app");
        let (at, cursor) = spots(before)[spot];
        // From the client's surface, and the shape that it may have there.
        desk.go(inside(before));
        assert_eq!(desk.comp.cursor_shape(), "Default", "{cursor}: control");
        client.pump();
        let clicks = client.pointer_buttons().len();
        desk.go(at);
        assert_eq!(desk.comp.cursor_shape(), cursor);
        desk.button(RIGHT, true);
        desk.go((at.0 + 20, at.1 + 10));
        desk.button(RIGHT, false);
        assert_eq!(desk.frame("a.app"), before, "{cursor}: the right button");
        for button in [RIGHT, MIDDLE] {
            desk.go(at);
            desk.button(button, true);
            desk.button(button, false);
            assert_eq!(desk.comp.cursor_shape(), cursor, "after a click");
        }

        let resized = |(x, y): (i32, i32)| {
            let name = cursor.trim_end_matches("Resize").to_lowercase();
            let mut at = before;
            if name.contains('n') {
                (at.y, at.height) = (at.y + y, at.height - y);
            }
            if name.contains('s') {
                at.height += y;
            }
            if name.contains('w') {
                (at.x, at.width) = (at.x + x, at.width - x);
            }
            if name.contains('e') {
                at.width += x;
            }
            at
        };
        for (is_kept, by) in [(false, (40, 30)), (true, (-20, 16)), (true, (24, -18))] {
            let before = desk.frame("a.app");
            let (at, cursor) = spots(before)[spot];
            desk.go(at);
            desk.button(LEFT, true);
            desk.go((at.0 + by.0, at.1 + by.1));
            assert_eq!(desk.comp.cursor_shape(), cursor, "while it is held");
            if !is_kept {
                assert_eq!(desk.frame("a.app"), resized(by), "{cursor}");
                keyboard.key_press(KEY_ESC);
                desk.settle();
                assert_eq!(desk.frame("a.app"), before, "{cursor}: Escape");
                assert_eq!(desk.comp.cursor_shape(), "Default", "{cursor}: Escape");
                desk.go((at.0 + 90, at.1 + 90));
            }
            desk.button(LEFT, false);
            let expected = if is_kept { by } else { (0, 0) };
            let is = desk.frame("a.app");
            let moved = |a: Rectangle, b: Rectangle| {
                [b.x - a.x, b.y - a.y, b.width - a.width, b.height - a.height]
            };
            let wanted = {
                let from_first = resized(expected);
                let first = resized((0, 0));
                moved(first, from_first)
            };
            assert_eq!(moved(before, is), wanted, "{cursor}: {by:?}");
            client.redraw();
            desk.settle();
            assert_eq!(desk.frame("a.app"), is, "{cursor}: drawn");
        }
        let is = desk.frame("a.app");
        let size = Some((is.width, is.height - TITLE_BAR));
        assert!(client.wait_until(|c| c.last_configure() == size));
        assert_eq!(client.pointer_buttons().len(), clicks, "{cursor}");
    }
    client.detach();
}

/// Foot may acknowledge a size and say that it is its window before it has drawn that, and does not
/// say it again as it draws. The window is what it has drawn in the end, and across from the edges
/// that were dragged it stays where it was. So it is for one that draws a shadow, with a size that
/// it chooses.
// Mutation checks: go by what wlroots makes of it; take the shadow for a part of the window; have
// the edges, or what it was told, be forgotten with a commit that draws nothing; or never.
#[test]
fn a_window_is_what_was_drawn_after_its_size_was_acknowledged() {
    let say = |desk: &mut Desk, client: &mut TestClient, shadow: i32, size: (i32, i32)| {
        client.set_window_geometry((shadow, shadow), size);
        client.commit();
        client.pump();
        desk.settle();
    };
    let draw = |desk: &mut Desk, client: &mut TestClient, shadow: i32, (w, h): (i32, i32)| {
        client.attach_pattern_buffer(w + 2 * shadow, h + 2 * shadow, |_, _| 0);
        client.commit();
        client.pump();
        desk.settle();
    };
    let mut desk = Desk::new();
    let other = desk.map("other");
    let mut client = desk.map("late");
    client.answer_later();
    say(&mut desk, &mut client, 0, (500, 300));
    draw(&mut desk, &mut client, 0, (500, 300));
    desk.place("late", (300, 150));
    // The right bottom corner, and the left top one.
    for (spot, by) in [
        (7, (80, 60)),
        (7, (-90, -40)),
        (4, (-70, -50)),
        (4, (90, 60)),
        (4, (-30, 20)),
    ] {
        let case = format!("{spot} by {by:?}");
        let was = desk.frame("late");
        desk.drag(spots(was)[spot].0, by);
        client.pump();
        let asked = desk.frame("late");
        let told = (asked.width, asked.height - TITLE_BAR);
        assert_eq!(client.last_configure(), Some(told), "{case}: control");
        assert_ne!(asked, was, "{case}: control");
        while client.ack_next() > 0 {}
        say(&mut desk, &mut client, 0, told);
        // What it is told as the focus moves meanwhile is the same still.
        for name in ["other", "late"] {
            desk.send(DbCommand::Focus(desk.id(name)));
            client.pump();
            assert_eq!(client.last_configure(), Some(told), "{case}, {name}");
            while client.ack_next() > 0 {}
            client.commit();
            client.pump();
            desk.settle();
        }
        draw(&mut desk, &mut client, 0, told);
        assert_eq!(desk.frame("late"), asked, "{case}");
    }
    // One that does not take what it is told, and draws that, is not told so any more.
    let has = desk.frame("late");
    desk.drag(spots(has)[7].0, (5, 5));
    client.pump();
    while client.ack_next() > 0 {}
    client.commit();
    client.pump();
    let size = (has.width, has.height - TITLE_BAR);
    draw(&mut desk, &mut client, 0, size);
    assert_eq!(desk.frame("late"), has, "it has what it draws");
    for name in ["other", "late"] {
        desk.send(DbCommand::Focus(desk.id(name)));
        client.pump();
        assert_eq!(client.last_configure(), Some(size), "{name}");
    }
    client.detach();
    other.detach();

    let mut client = desk.map("shadow");
    for (round, size) in [(400, 250), (500, 350), (450, 300), (520, 310)]
        .into_iter()
        .enumerate()
    {
        say(&mut desk, &mut client, 20, size);
        draw(&mut desk, &mut client, 20, size);
        // It had none before the first, so nothing tells that yet.
        if round > 0 {
            let is = desk.frame("shadow");
            assert_eq!((is.width, is.height - TITLE_BAR), size, "a shadow");
        }
    }
    client.detach();
}

/// Commit without a new picture, having said that this is the window, if anything.
fn commit_bare(desk: &mut Desk, client: &mut TestClient, says: Option<(i32, i32)>) {
    client.ack_all();
    if let Some(size) = says {
        client.set_window_geometry((0, 0), size);
    }
    client.commit();
    client.pump();
    desk.settle();
}

/// Draw all of the window, and say nothing of it.
fn draw_late(desk: &mut Desk, client: &mut TestClient, (w, h): (i32, i32)) {
    client.attach_pattern_buffer(w, h, |_, _| 0);
    client.commit();
    client.pump();
    desk.settle();
}

/// A drag may turn round before the client has drawn any of it. What it drew last had no shadow.
// Mutation check: take what is left over of the old picture for a shadow.
#[test]
fn a_drag_that_turns_round_is_followed() {
    let mut desk = Desk::new();
    let mut client = desk.map("turns");
    client.answer_later();
    client.set_window_geometry((0, 0), (500, 300));
    draw_late(&mut desk, &mut client, (500, 300));
    for steps in [[-60, 20], [-8, 8], [40, -50], [-60, -10]] {
        let was = desk.frame("turns");
        let at = spots(was)[7].0;
        desk.go(at);
        desk.button(LEFT, true);
        for by in steps {
            desk.go((at.0 + by, at.1 + by));
            let is = desk.frame("turns");
            assert_eq!((is.width, is.height), (was.width + by, was.height + by));
            client.pump();
            let told = client.last_configure();
            commit_bare(&mut desk, &mut client, told);
        }
        desk.button(LEFT, false);
        client.pump();
        let told = client.last_configure();
        commit_bare(&mut desk, &mut client, told);
        let told = client.last_configure().unwrap();
        draw_late(&mut desk, &mut client, told);
        let is = desk.frame("turns");
        assert_eq!((is.width, is.height - TITLE_BAR), told, "{steps:?}");
    }
    client.detach();
}

/// The old picture is no choice of a size, also where there is no room for it. So a window that
/// had to be small has its size again after that, and is told so.
// Mutation checks: have what a client has not drawn be its choice; go on telling it the size from
// before the last change.
#[test]
fn an_old_picture_is_no_choice() {
    for says in [true, false] {
        for between in [&[2.0][..], &[2.0, 3.0], &[2.0, 3.0, 2.0]] {
            // Whether it draws what it is told, and whether it draws the first small size at all.
            for (is_exact, draws) in [(true, false), (false, false), (false, true)] {
                let case = format!("says {says}, {between:?}, exact {is_exact}, draws {draws}");
                let mut desk = Desk::new();
                let name = OutputManagerClient::outputs(&desk.comp.socket)[0]
                    .name
                    .clone();
                let mut client = desk.map("old");
                client.answer_later();
                if says {
                    client.set_window_geometry((0, 0), (900, 600));
                }
                draw_late(&mut desk, &mut client, (900, 600));
                for (step, scale) in between.iter().chain(&[1.0]).enumerate() {
                    let scale = OutputChange::Scale(*scale);
                    OutputManagerClient::apply(&desk.comp.socket, &name, scale);
                    desk.comp.settle();
                    client.pump();
                    let told = client.last_configure().filter(|_| says);
                    commit_bare(&mut desk, &mut client, told);
                    if draws && step == 0 {
                        let (w, h) = client.last_configure().expect("a size");
                        if says {
                            client.set_window_geometry((0, 0), (w - 4, h - 10));
                        }
                        draw_late(&mut desk, &mut client, (w - 4, h - 10));
                    }
                }
                assert_eq!(client.last_configure(), Some((900, 600)), "{case}");
                // It takes a little less.
                let size = if is_exact { (900, 600) } else { (896, 590) };
                if says {
                    client.set_window_geometry((0, 0), size);
                }
                draw_late(&mut desk, &mut client, size);
                let is = desk.frame("old");
                assert_eq!((is.width, is.height - TITLE_BAR), size, "{case}");
                client.detach();
            }
        }
    }
}

/// What a client was told and has yet to draw outlasts a change of the scale: what the user has made
/// of the window by an edge, and its half of the screen.
// Mutation checks: have the old picture be the window's own size; have a snapped one that has its
// old picture be there already.
#[test]
fn what_is_yet_to_be_drawn_outlasts_a_scale() {
    for is_snapped in [false, true] {
        let mut desk = Desk::new();
        let name = OutputManagerClient::outputs(&desk.comp.socket)[0]
            .name
            .clone();
        let mut client = desk.map("yet");
        client.answer_later();
        client.set_window_geometry((0, 0), (500, 250));
        draw_late(&mut desk, &mut client, (500, 250));
        let at = desk.frame("yet");
        if is_snapped {
            desk.drag((at.x + 100, at.y + 10), (-at.x - 100, 300));
        } else {
            desk.drag(spots(at)[3].0, (80, 0));
        }
        client.pump();
        let told = client.last_configure().expect("a size");
        assert_ne!(told, (500, 250), "control");
        if is_snapped {
            client.set_window_geometry((0, 0), told);
            draw_late(&mut desk, &mut client, told);
        }
        commit_bare(&mut desk, &mut client, None);
        for scale in [2.0, 1.0] {
            let scale = OutputChange::Scale(scale);
            OutputManagerClient::apply(&desk.comp.socket, &name, scale);
            desk.comp.settle();
            client.pump();
            commit_bare(&mut desk, &mut client, None);
        }
        client.pump();
        assert_eq!(client.last_configure(), Some(told), "snapped {is_snapped}");
        client.set_window_geometry((0, 0), told);
        draw_late(&mut desk, &mut client, told);
        let is = desk.frame("yet");
        assert_eq!((is.width, is.height - TITLE_BAR), told);
        client.detach();
    }
}

/// A window that is dragged off its half of the screen before it has drawn that has the size that it
/// had before, and is told so, whatever the scale does meanwhile. Back on it by Escape it is told that
/// one again, drawn or not in between.
// Mutation checks: go on telling it the size of the half once it is off that; forget that as it comes
// off; have it be back with the size of its old picture.
#[test]
fn a_window_may_come_off_its_half_before_it_has_drawn_that() {
    for (escapes, scales, draws) in [
        (false, &[][..], false),
        (false, &[2.0, 1.0], false),
        (true, &[], false),
        (true, &[], true),
    ] {
        let case = format!("escapes {escapes}, {scales:?}, draws {draws}");
        let mut desk = Desk::new();
        let name = OutputManagerClient::outputs(&desk.comp.socket)[0]
            .name
            .clone();
        let mut keyboard = VirtualKeyboardClient::spawn(&desk.comp.socket);
        let mut client = desk.map("half");
        client.answer_later();
        client.set_window_geometry((0, 0), (500, 250));
        draw_late(&mut desk, &mut client, (500, 250));
        let at = desk.frame("half");
        desk.drag((at.x + 100, at.y + 10), (-at.x - 100, 300));
        client.pump();
        let half = client.last_configure().expect("a size");
        assert_ne!(half, (500, 250), "{case}: control");
        commit_bare(&mut desk, &mut client, None);
        let at = desk.frame("half");
        assert_eq!((at.width, at.height - TITLE_BAR), (500, 250), "{case}");
        desk.go((at.x + 100, at.y + 10));
        desk.button(LEFT, true);
        desk.go((at.x + 300, at.y + 100));
        client.pump();
        assert_eq!(client.last_configure(), Some((500, 250)), "{case}: off");
        commit_bare(&mut desk, &mut client, None);
        if draws {
            draw_late(&mut desk, &mut client, (500, 250));
        }
        if escapes {
            keyboard.key_press(KEY_ESC);
            desk.settle();
        }
        desk.button(LEFT, false);
        for scale in scales {
            let scale = OutputChange::Scale(*scale);
            OutputManagerClient::apply(&desk.comp.socket, &name, scale);
            desk.comp.settle();
            client.pump();
            commit_bare(&mut desk, &mut client, None);
        }
        client.pump();
        let size = if escapes { half } else { (500, 250) };
        assert_eq!(client.last_configure(), Some(size), "{case}: at the end");
        client.set_window_geometry((0, 0), size);
        draw_late(&mut desk, &mut client, size);
        let is = desk.frame("half");
        assert_eq!((is.width, is.height - TITLE_BAR), size, "{case}");
        client.detach();
    }
}

/// To be fullscreen for a while is nothing to a window that has yet to draw its half of the screen.
// Mutation check: have it go back to its old picture.
#[test]
fn a_window_goes_back_to_the_half_that_it_has_yet_to_draw() {
    let mut desk = Desk::new();
    let mut client = desk.map("half");
    client.answer_later();
    client.set_window_geometry((0, 0), (500, 250));
    draw_late(&mut desk, &mut client, (500, 250));
    let at = desk.frame("half");
    desk.drag((at.x + 100, at.y + 10), (-at.x - 100, 300));
    client.pump();
    let place = desk.frame("half");
    let half = client.last_configure().expect("a size");
    commit_bare(&mut desk, &mut client, None);
    assert_ne!(desk.frame("half"), place, "control");
    let id = desk.id("half");
    for (is_on, size) in [(true, desk.size), (false, half)] {
        desk.send(DbCommand::Fullscreen(id, is_on));
        client.pump();
        assert_eq!(client.last_configure(), Some(size), "fullscreen {is_on}");
        commit_bare(&mut desk, &mut client, Some(size));
        draw_late(&mut desk, &mut client, size);
    }
    assert_eq!(desk.frame("half"), place);
    client.detach();
}

/// The same for one that is maximized or fullscreen, with our title bar or its own: it is told all
/// of that again if it is back there before it has drawn anything else, and its own size after it.
/// That is what the user has made of it by an edge, also if it has yet to draw that, and there.
// Mutation checks: tell it the other size there; have what it goes back to be its old picture, or
// be where that was.
#[test]
fn what_is_yet_to_be_drawn_is_not_mixed_up_with_all_of_the_screen() {
    type Command = fn(icedtea_contract::WindowId, bool) -> DbCommand;
    for (name, command) in [
        ("maximized", DbCommand::Maximize as Command),
        ("fullscreen", DbCommand::Fullscreen as Command),
    ] {
        for bar in [TITLE_BAR, 0] {
            let case = format!("{name}, with {bar}");
            let mut desk = Desk::new();
            let mut client = if bar > 0 {
                desk.map("all")
            } else {
                TestClient::map_toplevel_with_own_bar(&desk.comp.socket, "all", "all", 0)
            };
            client.answer_later();
            client.set_window_geometry((0, 0), (500, 250));
            draw_late(&mut desk, &mut client, (500, 250));
            let at = desk.frame("all");
            let id = desk.id("all");
            let told = |desk: &mut Desk, client: &mut TestClient, is_on| {
                desk.send(command(id, is_on));
                client.pump();
                client.last_configure().expect("a size")
            };
            let all = told(&mut desk, &mut client, true);
            assert_ne!(all, (500, 250), "{case}: control");
            client.set_window_geometry((0, 0), all);
            commit_bare(&mut desk, &mut client, None);
            draw_late(&mut desk, &mut client, all);
            for round in 0..2 {
                let is = told(&mut desk, &mut client, false);
                assert_eq!(is, (500, 250), "{case}: {round}");
                commit_bare(&mut desk, &mut client, None);
                let is = told(&mut desk, &mut client, true);
                assert_eq!(is, all, "{case}: {round}, there again");
                commit_bare(&mut desk, &mut client, None);
            }
            assert_eq!(told(&mut desk, &mut client, false), (500, 250), "{case}");
            commit_bare(&mut desk, &mut client, Some((500, 250)));
            draw_late(&mut desk, &mut client, (500, 250));
            assert_eq!(desk.frame("all"), at, "{case}: as it was");
            if bar == 0 {
                client.detach();
                continue;
            }

            desk.place("all", (300, 150));
            let was = desk.frame("all");
            desk.drag(spots(was)[4].0, (-80, -40));
            let asked = desk.frame("all");
            assert_ne!(asked, was, "{case}: control");
            client.pump();
            commit_bare(&mut desk, &mut client, None);
            assert_eq!(told(&mut desk, &mut client, true), all, "{case}");
            commit_bare(&mut desk, &mut client, Some(all));
            draw_late(&mut desk, &mut client, all);
            let size = (asked.width, asked.height - TITLE_BAR);
            assert_eq!(told(&mut desk, &mut client, false), size, "{case}");
            commit_bare(&mut desk, &mut client, Some(size));
            draw_late(&mut desk, &mut client, size);
            assert_eq!(desk.frame("all"), asked, "{case}: by an edge");
            client.detach();
        }
    }
}

/// A client that has not drawn for long what it was told does not take it, as a terminal does not that
/// is made larger by less than a cell, and only says that it heard. Its window is where it was after
/// it was maximized, fullscreen or snapped, and not where it would have been with that size. Before
/// that it may still draw it.
// Mutation checks: have it be on its way for good; have it take its time anew with each commit.
#[test]
fn a_size_that_was_refused_moves_nothing() {
    const KEY_LEFTMETA: u32 = 125;
    const KEY_LEFTSHIFT: u32 = 42;
    const KEY_LEFT: u32 = 105;
    for state in ["maximized", "fullscreen", "snapped"] {
        for (by, wait) in [((-5, -7), 1000), ((-80, -60), 1000), ((-80, -60), 0)] {
            let case = format!("{state}, {by:?}, twice {wait} ms");
            let mut desk = Desk::new();
            let mut keyboard = VirtualKeyboardClient::spawn(&desk.comp.socket);
            let mut client = desk.map("refuses");
            client.answer_later();
            client.set_window_geometry((0, 0), (500, 300));
            draw_late(&mut desk, &mut client, (500, 300));
            desk.place("refuses", (300, 150));
            let id = desk.id("refuses");
            let was = desk.frame("refuses");
            desk.drag(spots(was)[4].0, by);
            let asked = desk.frame("refuses");
            assert_ne!(asked, was, "{case}: control");
            client.pump();
            commit_bare(&mut desk, &mut client, None);
            assert_eq!(desk.frame("refuses"), was, "{case}: control");
            desk.comp.pass(wait);
            // It says something else of the same picture, which is no answer either.
            commit_bare(&mut desk, &mut client, Some((490, 295)));
            commit_bare(&mut desk, &mut client, Some((500, 300)));
            desk.comp.pass(wait);
            let now = desk.frame("refuses");
            assert_eq!(now, was, "{case}: control");

            let mut turn = |desk: &mut Desk, client: &mut TestClient, is_on: bool| {
                match state {
                    "maximized" => desk.send(DbCommand::Maximize(id, is_on)),
                    "fullscreen" => desk.send(DbCommand::Fullscreen(id, is_on)),
                    _ => {
                        keyboard.key_down(KEY_LEFTMETA);
                        if !is_on {
                            keyboard.key_down(KEY_LEFTSHIFT);
                        }
                        keyboard.key_press(KEY_LEFT);
                        if !is_on {
                            keyboard.key_up(KEY_LEFTSHIFT);
                        }
                        keyboard.key_up(KEY_LEFTMETA);
                        keyboard.pump();
                        desk.settle();
                    }
                }
                client.pump();
                let told = client.last_configure().expect("a size");
                commit_bare(desk, client, Some(told));
                draw_late(desk, client, told);
            };
            turn(&mut desk, &mut client, true);
            let there = desk.frame("refuses");
            assert!(there.x < 10 && there.height > 600, "{case}: {there:?}");
            turn(&mut desk, &mut client, false);
            let expected = if wait > 0 { was } else { asked };
            assert_eq!(desk.frame("refuses"), expected, "{case}");
            client.detach();
        }
    }
}

/// A window that was made larger by its left top corner is where that has it, however the client draws
/// it while it is dragged by its title bar, and Escape ends that.
// Mutation check: have the edges be forgotten with a commit that draws nothing.
#[test]
fn escape_from_a_drag_leaves_the_edges_as_they_were_made() {
    for (bare_during, draws_during) in [(true, false), (true, true), (false, false)] {
        let case = format!("bare {bare_during}, drawn {draws_during} during the drag");
        let mut desk = Desk::new();
        let mut keyboard = VirtualKeyboardClient::spawn(&desk.comp.socket);
        let mut client = desk.map("escapes");
        client.answer_later();
        client.set_window_geometry((0, 0), (500, 300));
        draw_late(&mut desk, &mut client, (500, 300));
        desk.place("escapes", (300, 150));
        let was = desk.frame("escapes");
        desk.drag(spots(was)[4].0, (-80, -60));
        let asked = desk.frame("escapes");
        assert_ne!(asked, was, "{case}: control");
        client.pump();
        let told = client.last_configure().expect("a size");
        desk.go((asked.x + 100, asked.y + 10));
        desk.button(LEFT, true);
        desk.go((asked.x + 200, asked.y + 90));
        client.pump();
        if bare_during {
            commit_bare(&mut desk, &mut client, None);
            let is = desk.frame("escapes");
            assert_eq!((is.width, is.height), (was.width, was.height), "{case}");
        }
        if draws_during {
            client.set_window_geometry((0, 0), told);
            draw_late(&mut desk, &mut client, told);
        }
        keyboard.key_press(KEY_ESC);
        desk.settle();
        desk.button(LEFT, false);
        client.pump();
        if !draws_during {
            commit_bare(&mut desk, &mut client, None);
            client.set_window_geometry((0, 0), told);
            draw_late(&mut desk, &mut client, told);
        }
        assert_eq!(desk.frame("escapes"), asked, "{case}");
        client.detach();
    }
}

/// A client that takes nothing of a drag to the left, and does not say so by drawing, chooses
/// another size much later. That has nothing to do with the drag any more.
// Mutation checks: have the edges stay for good; have them be forgotten with the first commit.
#[test]
fn the_edges_of_a_drag_do_not_count_for_ever() {
    for (wait, is_left) in [(0, true), (2100, false)] {
        let mut desk = Desk::new();
        let mut client = desk.map("silent");
        client.answer_later();
        client.set_window_geometry((0, 0), (500, 300));
        draw_late(&mut desk, &mut client, (500, 300));
        desk.place("silent", (300, 150));
        let was = desk.frame("silent");
        desk.drag(spots(was)[4].0, (-40, -30));
        client.pump();
        commit_bare(&mut desk, &mut client, None);
        assert_eq!(desk.frame("silent"), was, "{wait} ms: control");
        desk.comp.pass(wait);
        client.set_window_geometry((0, 0), (600, 380));
        draw_late(&mut desk, &mut client, (600, 380));
        let (x, y) = if is_left { (200, 70) } else { (300, 150) };
        let expected = rectangle(x, y, 600, 380 + TITLE_BAR);
        assert_eq!(desk.frame("silent"), expected, "{wait} ms");
        client.detach();
    }
}

/// A terminal is as large as before after any number of changes of the scale, and where it was:
/// one that fits at each, one that does not, and one that the user has made larger by an edge.
/// Also if it hears of the scale long after it was told what size it has, as one that was covered.
// Mutation checks: always tell it the size that it has; have what it draws for another scale be a choice
// of its size.
#[test]
fn a_terminal_does_not_get_smaller_with_each_scale() {
    for (first, second) in [(1.0, 1.75), (1.25, 1.5)] {
        for (size, by) in [((636, 364), 0), ((950, 500), 0), ((400, 300), 350)] {
            let case = format!("{first} and {second}, {size:?} and {by}");
            let mut desk = Desk::new();
            let name = OutputManagerClient::outputs(&desk.comp.socket)[0]
                .name
                .clone();
            let scale = |desk: &mut Desk, scale: f64| {
                OutputManagerClient::apply(&desk.comp.socket, &name, OutputChange::Scale(scale));
                desk.size = desk.comp.output_size();
            };
            scale(&mut desk, first);
            let mut terminal = Terminal::open(&desk.comp, "cells", CELL, size);
            assert!((terminal.scale - first).abs() < 0.01, "{case}: control");
            // Somewhere that it cannot stay with the other scale.
            desk.drag((100, 10), (60, 44));
            assert!(desk.frame("cells").y > 0, "{case}: control");
            if by > 0 {
                let at = desk.frame("cells");
                desk.drag(spots(at)[3].0, (by, 0));
                terminal.answer(&desk.comp, true);
                assert!(desk.frame("cells").width > at.width + by - 10, "{case}");
            }
            let before = desk.frame("cells");
            let mut between = None;
            for round in 0..10 {
                scale(&mut desk, second);
                terminal.answer(&desk.comp, true);
                let is = desk.frame("cells");
                assert_eq!(*between.get_or_insert(is), is, "{case}, {round}");
                scale(&mut desk, first);
                terminal.answer(&desk.comp, true);
                assert_eq!(desk.frame("cells"), before, "{case}, {round}");
            }
            assert!((terminal.scale - first).abs() < 0.01, "{case}: control");
            for next in [second, first] {
                scale(&mut desk, next);
                terminal.answer(&desk.comp, false);
                desk.comp.pass(2100);
                terminal.answer(&desk.comp, true);
            }
            assert_eq!(desk.frame("cells"), before, "{case}, late");
            terminal.client.detach();
        }
    }
}

/// A size that a client chooses is its own from then on, however soon after another scale that is,
/// and it is told no other: not at once, not as the focus moves, and not with the next scale.
// Mutation checks: tell it what it was given; have a larger one be its answer.
#[test]
fn a_client_has_the_size_that_it_chooses() {
    for wait in [0, 500, 1500, 2300] {
        let desk = Desk::new();
        let name = OutputManagerClient::outputs(&desk.comp.socket)[0]
            .name
            .clone();
        let scale = |scale: f64| {
            OutputManagerClient::apply(&desk.comp.socket, &name, OutputChange::Scale(scale));
        };
        let mut window = Terminal::open(&desk.comp, "chooses", NO_CELL, (600, 300));
        scale(1.25);
        window.catch_up(&desk.comp);
        assert!(window.answer_once(true), "{wait} ms: control");
        desk.comp.pass(wait);
        window.resize((800, 450));
        let heard = window.client.sizes().len();
        let mut assert_has_it = |when: &str| {
            window.answer(&desk.comp, true);
            let is = desk.frame("chooses");
            assert_eq!(
                (is.width, is.height - TITLE_BAR),
                (800, 450),
                "{wait} ms, {when}"
            );
        };
        assert_has_it("at once");
        let mut other = TestClient::map_decorated_toplevel(&desk.comp.socket, "other", "other");
        assert_has_it("without the focus");
        other.pump();
        other.detach();
        desk.comp.settle();
        assert_has_it("with it again");
        for next in [1.0, 1.25, 1.0] {
            scale(next);
            assert_has_it("another scale");
        }
        let told = &window.client.sizes()[heard..];
        assert!(
            told.iter().all(|size| *size == (800, 450)),
            "{wait} ms: {told:?}"
        );
        window.client.detach();
    }
}

/// Foot acknowledges a size at once and draws it some time later. What it is told meanwhile, as the
/// focus moves, is the same size still, and to draw its old one once more loses nothing. Also if the
/// scale changes only long after.
// Mutation checks: tell it the size that it has with what else it is told; tell it what it has just
// drawn itself.
#[test]
fn a_terminal_may_draw_later_than_it_acknowledges() {
    for (first, second) in [(1.0, 1.75), (1.25, 1.5)] {
        for (is_focus, is_late, rounds, wait) in [
            (true, false, 10, 0),
            (false, true, 10, 0),
            (true, false, 2, 4000),
        ] {
            let case = format!("{first} and {second}, focus {is_focus}, late {is_late}, {wait}");
            let desk = Desk::new();
            let name = OutputManagerClient::outputs(&desk.comp.socket)[0]
                .name
                .clone();
            let scale = |scale: f64| {
                OutputManagerClient::apply(&desk.comp.socket, &name, OutputChange::Scale(scale));
            };
            scale(first);
            let mut terminal = Terminal::open(&desk.comp, "cells", CELL, (336, 208));
            let before = desk.frame("cells");
            for round in 0..rounds {
                for next in [second, first] {
                    desk.comp.pass(wait);
                    scale(next);
                    terminal.catch_up(&desk.comp);
                    terminal.ack();
                    terminal.redraw();
                    terminal.catch_up(&desk.comp);
                    let mut told = terminal.ack();
                    if is_late {
                        terminal.redraw();
                    }
                    if is_focus {
                        let other = TestClient::map_toplevel(&desk.comp.socket, "other", "other");
                        terminal.catch_up(&desk.comp);
                        told = terminal.ack().or(told);
                        other.detach();
                        terminal.catch_up(&desk.comp);
                        told = terminal.ack().or(told);
                    }
                    if let Some(told) = told {
                        terminal.resize(told);
                    }
                    terminal.answer(&desk.comp, true);
                }
                assert_eq!(desk.frame("cells"), before, "{case}: {round}");
            }
            terminal.client.detach();
        }
    }
}

/// A film has a buffer of any size, and that may be by chance what the window would have at another
/// scale. It is not drawn for that, as nobody told it of one.
// Mutation check: go by the buffer alone.
#[test]
fn a_film_is_not_drawn_for_another_scale() {
    for (is_changed, wait) in [(false, 0), (true, 0), (true, 2300)] {
        let case = format!("changed {is_changed}, {wait} ms");
        let desk = Desk::new();
        let name = OutputManagerClient::outputs(&desk.comp.socket)[0]
            .name
            .clone();
        let scale = || {
            OutputManagerClient::apply(&desk.comp.socket, &name, OutputChange::Scale(1.25));
        };
        if !is_changed {
            scale();
        }
        let mut window = Terminal::open(&desk.comp, "film", NO_CELL, (600, 300));
        if is_changed {
            scale();
            window.answer(&desk.comp, true);
        }
        assert!((window.scale - 1.25).abs() < 0.01, "{case}: control");
        desk.comp.pass(wait);
        let heard = window.client.sizes().len();
        window.show_film((400, 200), (800, 400));
        window.catch_up(&desk.comp);
        let is = desk.frame("film");
        assert_eq!((is.width, is.height - TITLE_BAR), (400, 200), "{case}");
        let told = &window.client.sizes()[heard..];
        assert!(
            told.iter().all(|size| *size == (400, 200)),
            "{case}: {told:?}"
        );
        window.client.detach();
    }
}

/// Whatever is above a grip has the pointer there: a window, the bar, a menu. What is below has it
/// right beyond the grip. The window whose edge is taken comes to the front, and one that shows
/// where the pointer goes meanwhile hears nothing of the button.
// Mutation checks: have a grip above all windows, or be of the topmost window alone; go by the
// windows and not by the scene; have the grips above what else is in the window's tree; have the
// client there get the pointer as it is held.
#[test]
fn what_is_above_an_edge_wins() {
    let mut desk = Desk::new();
    let mut below = desk.map("below.app");
    desk.place("below.app", (100, 100));
    let mut above = desk.map("above.app");
    desk.place("above.app", (400, 200));
    let clicks = |client: &mut TestClient| {
        client.pump();
        client.pointer_buttons().len()
    };
    let (under, over) = (desk.frame("below.app"), desk.frame("above.app"));
    assert!(under.x + under.width > over.x + 40, "they overlap");
    assert!(under.y + under.height > over.y + 100, "they overlap");

    // The left edge of the one above is over the other one's content.
    let edge = (over.x - 1, over.y + 60);
    let had = (clicks(&mut below), clicks(&mut above));
    desk.go(edge);
    assert_eq!(desk.comp.cursor_shape(), "WResize");
    desk.button(LEFT, true);
    desk.button(LEFT, false);
    assert_eq!((clicks(&mut below), clicks(&mut above)), had, "on the grip");
    let beyond = (
        over.x - 1 - icedtea_compositor::decoration::GRIP_WIDTH,
        edge.1,
    );
    desk.go(beyond);
    assert_eq!(desk.comp.cursor_shape(), "Default");
    assert!(desk.window("above.app").focused, "control");
    desk.button(LEFT, true);
    desk.button(LEFT, false);
    assert_eq!(clicks(&mut below), had.0 + 2, "beyond it");
    assert!(desk.window("below.app").focused);
    assert_eq!(desk.frame("above.app"), over);

    // Now that one is in front, and covers the edge.
    desk.go(edge);
    assert_eq!(desk.comp.cursor_shape(), "Default");
    desk.drag(edge, (-50, 0));
    assert_eq!(clicks(&mut below), had.0 + 4, "a covered edge");
    assert_eq!(desk.frame("above.app"), over);
    assert_eq!(desk.frame("below.app"), under);

    // By an edge that shows still it comes to the front.
    let bottom = (over.x + over.width - 60, over.y + over.height);
    desk.drag(bottom, (0, 10));
    assert!(desk.window("above.app").focused);
    assert_eq!(desk.frame("above.app").height, over.height + 10);

    // As small as can be, and further on over the other one and itself.
    let mut backdrop = TestClient::map_layer_backdrop(&desk.comp.socket);
    desk.settle();
    let had = (clicks(&mut below), clicks(&mut above));
    let entered = (below.pointer_enters(), above.pointer_enters());
    let right = (over.x + over.width, over.y + 60);
    desk.go(right);
    desk.button(LEFT, true);
    backdrop.pump();
    let on_desktop = (backdrop.pointer_enters(), backdrop.pointer_buttons().len());
    for x in [over.x + 20, over.x - 100, 20] {
        desk.go((x, right.1));
        assert_eq!(desk.comp.cursor_shape(), "EResize", "{x}");
    }
    let is_told = (clicks(&mut below), clicks(&mut above));
    assert_eq!(is_told, had, "while it is held");
    assert_eq!((below.pointer_enters(), above.pointer_enters()), entered);
    desk.button(LEFT, false);
    assert_eq!((clicks(&mut below), clicks(&mut above)), had, "let go of");
    backdrop.pump();
    assert_eq!(backdrop.pointer_buttons().len(), on_desktop.1);
    let smallest = icedtea_compositor::input::MIN_WINDOW_SIZE.0;
    assert_eq!(desk.frame("above.app").width, smallest);
    above.redraw();
    desk.settle();
    desk.go((over.x - 100, right.1));
    clicks(&mut below);
    assert!(
        below.pointer_enters() > entered.0,
        "it has the pointer again"
    );

    // A menu of the window itself, over its own edge.
    let at = desk.frame("above.app");
    let menu = PopupSpec::new(80, 60)
        .anchor_rect(smallest - 20, 40, 1, 1)
        .anchor(PopupAnchor::BottomRight)
        .gravity(PopupGravity::BottomRight);
    above.open_popup(menu);
    desk.settle();
    let on_menu = (at.x + at.width + 1, at.y + TITLE_BAR + 60);
    // The edge is newer than the menu.
    for width in [smallest, 0] {
        above.set_size_limits((width, 0), (width, 0));
        desk.settle();
    }
    desk.go(on_menu);
    assert_eq!(desk.comp.cursor_shape(), "Default", "a menu");
    desk.drag(on_menu, (30, 0));
    assert_eq!(desk.frame("above.app"), at, "a menu");
    above.unmap_popup();
    desk.settle();
    desk.go((on_menu.0, on_menu.1 + 1));
    assert_eq!(desk.comp.cursor_shape(), "EResize", "control: no menu");
    above.detach();
    below.detach();
}

/// The bar has its place although the edge of a window is there.
// Mutation check: go by the windows alone.
#[test]
fn the_bar_wins_over_an_edge() {
    let mut desk = Desk::new();
    let client = desk.map("a.app");
    desk.place("a.app", (300, 40));
    let edge = (500, 38);
    desk.go(edge);
    assert_eq!(desk.comp.cursor_shape(), "NResize", "control");
    let mut bar = TestClient::map_layer_panel(&desk.comp.socket, 39);
    desk.settle();
    let at = desk.frame("a.app");
    assert_eq!((at.x, at.y), (300, 40), "it is right below the bar");
    desk.go((501, 37));
    assert_eq!(desk.comp.cursor_shape(), "Default");
    desk.drag(edge, (0, 60));
    assert_eq!(desk.frame("a.app"), at);
    bar.pump();
    assert_eq!(bar.pointer_buttons().len(), 2);
    client.detach();
}

/// The pointer rests where an edge is, while a panel comes over it and goes.
// Mutation check: look only while there is an edge.
#[test]
fn an_edge_below_a_resting_pointer_is_shown_once_nothing_covers_it() {
    let mut desk = Desk::new();
    let client = desk.map("a.app");
    desk.place("a.app", (300, 60));
    desk.go((500, 58));
    assert_eq!(desk.comp.cursor_shape(), "NResize", "control");
    let mut panel = TestClient::map_layer_cover(&desk.comp.socket, 80);
    desk.settle();
    assert_eq!(desk.comp.cursor_shape(), "Default", "covered");
    panel.unmap();
    panel.pump();
    desk.settle();
    assert_eq!(desk.comp.cursor_shape(), "NResize", "it is there again");
    client.detach();
}

/// A window that fills the screen has no edge to take, nor one that is not to be resized. A snapped one has those that are not the screen's. Nor is there one on a locked
/// screen, or where a window was that is gone from there.
// Mutation checks: leave out each of them; have a snapped window have all edges, or none; take a fixed width
// for a fixed height; keep the cursor when the window goes.
#[test]
fn only_an_edge_that_can_move_is_taken() {
    let mut desk = Desk::new();
    let mut client = desk.map("a.app");
    let id = desk.id("a.app");
    let cursors = |desk: &mut Desk, app_id: &str| {
        let at = desk.frame(app_id);
        let of = |((x, y), _): ((i32, i32), &str)| {
            desk.go((x, y));
            desk.comp.cursor_shape()
        };
        spots(at).map(of)
    };
    let all = [
        "NResize", "SResize", "WResize", "EResize", "NwResize", "NeResize", "SwResize", "SeResize",
    ];
    let none = ["Default"; 8];
    desk.place("a.app", (300, 150));
    let free = desk.frame("a.app");
    assert_eq!(cursors(&mut desk, "a.app"), all);

    desk.send(DbCommand::Maximize(id, true));
    let filled = desk.frame("a.app");
    assert_eq!(cursors(&mut desk, "a.app"), none, "maximized");
    desk.drag((filled.x + filled.width, 300), (-100, 0));
    assert_eq!(desk.frame("a.app"), filled, "maximized");
    desk.send(DbCommand::Maximize(id, false));
    desk.send(DbCommand::Fullscreen(id, true));
    desk.go((desk.size.0 - 1, 300));
    assert_eq!(desk.comp.cursor_shape(), "Default", "fullscreen");
    desk.send(DbCommand::Fullscreen(id, false));
    assert_eq!(desk.frame("a.app"), free);

    // Dragged to the left of the screen.
    let title = (free.x + 100, free.y + 10);
    desk.drag(title, (2 - title.0, 350 - title.1));
    client.redraw();
    let snapped = desk.frame("a.app");
    assert!(snapped.width < desk.size.0 / 2 && snapped.height > desk.size.1 / 2);
    let mut right = none;
    right[3] = "EResize";
    // The strips above and below are not there to have corners.
    assert_eq!(cursors(&mut desk, "a.app"), right, "snapped");
    desk.drag((snapped.x + snapped.width, 300), (50, 0));
    let wider = rectangle(snapped.x, snapped.y, snapped.width + 50, snapped.height);
    assert_eq!(desk.frame("a.app"), wider);
    client.redraw();
    assert_eq!(cursors(&mut desk, "a.app")[2], "WResize", "it floats now");
    desk.drag((300, snapped.y - 1), (0, 250));
    client.redraw();
    desk.place("a.app", (300, 150));

    for (min, max, expected, case) in [
        ((300, 200), (300, 200), none, "fixed"),
        (
            (300, 0),
            (300, 0),
            [
                "NResize", "SResize", "Default", "Default", "NResize", "NResize", "SResize",
                "SResize",
            ],
            "a fixed width",
        ),
        (
            (0, 200),
            (0, 200),
            [
                "Default", "Default", "WResize", "EResize", "Default", "Default", "Default",
                "Default",
            ],
            "a fixed height",
        ),
        ((100, 100), (500, 500), all, "not fixed"),
    ] {
        client.pump();
        client.set_size_limits(min, max);
        client.pump();
        desk.settle();
        let is = cursors(&mut desk, "a.app");
        if case == "a fixed width" {
            // Without a grip at the sides there is nothing beyond them.
            assert_eq!(is[..4], expected[..4], "{case}");
        } else {
            assert_eq!(is, expected, "{case}");
        }
    }

    // It goes from under the pointer.
    let (at, _) = spots(desk.frame("a.app"))[3];
    desk.go(at);
    assert_eq!(desk.comp.cursor_shape(), "EResize", "control");
    desk.send(DbCommand::Minimize(id, true));
    assert_eq!(desk.comp.cursor_shape(), "Default", "minimized");
    desk.send(DbCommand::Focus(id));
    desk.send(DbCommand::Minimize(id, false));

    let before = desk.frame("a.app");
    desk.go(at);
    let mut locker = SessionLockClient::spawn(&desk.comp.socket);
    locker.lock();
    assert!(locker.wait_locked());
    desk.go((at.0 + 1, at.1));
    assert_eq!(desk.comp.cursor_shape(), "Default", "locked");
    desk.drag(at, (60, 0));
    assert_eq!(desk.frame("a.app"), before, "locked");
    locker.unlock();
    desk.comp
        .wait_event(|e| matches!(e, icedtea_contract::Event::SessionLockChanged(false)));
    desk.send(DbCommand::Minimize(id, true));

    client.detach();
}

/// The client says how small and how large its window may be, without the title bar. The edge
/// across stays where it is.
// Mutation checks: ignore either; leave out the title bar; take what it says only with a commit
// that answers the last configure.
#[test]
fn an_edge_stops_at_what_the_client_allows() {
    let mut desk = Desk::new();
    let mut client = desk.map("a.app");
    desk.place("a.app", (300, 150));
    client.set_size_limits((400, 250), (700, 400));
    client.pump();
    desk.settle();
    let at = desk.frame("a.app");
    let (right, bottom) = (at.x + at.width, at.y + at.height);
    desk.drag((at.x - 2, at.y - 2), (500, 400));
    let small = rectangle(right - 400, bottom - 278, 400, 278);
    assert_eq!(desk.frame("a.app"), small);
    client.redraw();
    desk.drag((right + 1, bottom + 1), (300, 160));
    let large = rectangle(small.x, small.y, 700, 428);
    assert_eq!(desk.frame("a.app"), large);
    client.detach();
}

/// A client may take another size than it is asked to: whole lines of text, a fixed ratio, the one
/// that it has. The edges that were not taken stay where they are for that, also if it takes its
/// time to answer. What it does later of its own accord leaves the top left corner.
// Mutation checks: keep the top left corner; the right or the bottom edge alone; keep to the edges
// after the answer, or after one that is as asked; go by an answer to an earlier size; forget
// them for a click on an edge.
#[test]
fn the_edge_across_stays_for_a_client_that_takes_another_size() {
    let mut desk = Desk::new();
    let mut client = desk.map("a.app");
    let content = |at: Rectangle| (at.width, at.height - TITLE_BAR);
    let framed = |name: &str, was: Rectangle, (width, height): (i32, i32)| {
        let height = height + TITLE_BAR;
        let right = was.x + was.width - width;
        let bottom = was.y + was.height - height;
        let x = if name.contains('w') { right } else { was.x };
        let y = if name.contains('n') { bottom } else { was.y };
        rectangle(x, y, width, height)
    };
    for spot in 0..8 {
        desk.place("a.app", (300, 150));
        // A corner has it all, and each side its own edge.
        let cases = ["a few less", "as it was", "more", "as asked"];
        let is_whole = [4, 7].contains(&spot);
        for case in &cases[..if is_whole { 4 } else { 1 }] {
            let before = desk.frame("a.app");
            let (at, cursor) = spots(before)[spot];
            let name = cursor.trim_end_matches("Resize").to_lowercase();
            let context = format!("{cursor}: {case}");
            desk.drag(at, (30, 20));
            let asked = desk.frame("a.app");
            assert_ne!(asked, before, "{context}");
            let (width, height) = content(asked);
            let size = match *case {
                "a few less" => (width - 4, height - 7),
                "as it was" => content(before),
                "more" => (width + 60, height + 45),
                _ => (width, height),
            };
            client.draw(size);
            desk.settle();
            let is = desk.frame("a.app");
            assert_eq!(is, framed(&name, before, size), "{context}");
            // Of its own accord.
            let size = (size.0 - 11, size.1 - 5);
            client.draw(size);
            desk.settle();
            assert_eq!(desk.frame("a.app"), framed("", is, size), "{context}");
            client.draw(content(before));
            desk.settle();
        }
    }

    // It has yet to answer each step of the way as the edge is let go of.
    client.answer_later();
    let before = desk.frame("a.app");
    let (at, _) = spots(before)[4];
    desk.go(at);
    desk.button(LEFT, true);
    let mut steps = Vec::new();
    for step in 1..=4 {
        desk.go((at.0 + 20 * step, at.1 + 15 * step));
        steps.push(content(desk.frame("a.app")));
    }
    desk.button(LEFT, false);
    // A click on an edge does not place it.
    let asked = desk.frame("a.app");
    let (corner, cursor) = spots(asked)[4];
    desk.go(corner);
    assert_eq!(desk.comp.cursor_shape(), cursor, "control");
    desk.drag(corner, (0, 0));
    client.pump();
    let last = (content(asked).0 - 4, content(asked).1 - 7);
    let mut drawn = 0;
    loop {
        let size = steps.get(drawn).map_or(last, |it| (it.0 - 4, it.1 - 7));
        let left = client.answer_next(size);
        desk.settle();
        drawn += 1;
        if left == 0 {
            break;
        }
        assert_eq!(desk.frame("a.app"), asked, "{drawn}: it has more to answer");
    }
    assert!(drawn > steps.len(), "it answers late");
    assert_eq!(desk.frame("a.app"), framed("nw", before, last));
    client.detach();
}

/// Once something else has placed the window, its client's answer to the resize leaves that. And
/// none has the title bar go off the screen.
// Mutation checks: do not ask whether it is still where it was; have it go as high as it likes.
#[test]
fn the_edge_across_stays_only_where_the_resize_left_it() {
    let mut desk = Desk::new();
    let mut client = desk.map("a.app");
    desk.place("a.app", (300, 150));
    let before = desk.frame("a.app");
    let (corner, _) = spots(before)[4];
    desk.drag(corner, (40, 30));
    desk.place("a.app", (200, 100));
    let asked = desk.frame("a.app");
    let less = (asked.width - 4, asked.height - TITLE_BAR - 7);
    client.draw(less);
    desk.settle();
    let expected = rectangle(200, 100, less.0, less.1 + TITLE_BAR);
    assert_eq!(desk.frame("a.app"), expected);

    desk.place("a.app", (300, 40));
    let before = desk.frame("a.app");
    let (top, _) = spots(before)[0];
    desk.drag(top, (0, 60));
    let tall = (before.width, before.height + 80);
    client.draw(tall);
    desk.settle();
    let expected = rectangle(300, 0, tall.0, tall.1 + TITLE_BAR);
    assert_eq!(desk.frame("a.app"), expected);
    client.detach();
}

/// A button of the title bar that is below the edge of another window does not light up there, as
/// it is not what a press would take.
// Mutation checks: have it light up; look at the edge only after the button.
#[test]
fn a_button_below_an_edge_does_not_light_up() {
    let mut desk = Desk::new();
    let below = desk.map("below.app");
    desk.place("below.app", (100, 100));
    let close = icedtea_compositor::decoration::button_rects(desk.frame("below.app"))[2];
    let above = desk.map("above.app");
    let edge = close.x + close.width - 3;
    desk.place("above.app", (edge, 60));
    let y = close.y + close.height / 2;
    let mut screen = ScreencopyClient::spawn(&desk.comp.socket);
    let mut look = |desk: &mut Desk, at: (i32, i32)| {
        desk.go(at);
        let picture = screen.capture();
        let shape = desk.comp.cursor_shape();
        let color = picture.rgb(close.x as usize + 3, close.y as usize + 3);
        (shape, color)
    };
    let (_, plain) = look(&mut desk, (close.x - 200, y));
    let (_, lit) = look(&mut desk, (close.x + 4, y));
    assert_ne!(lit, plain, "control");
    let on_edge = look(&mut desk, (edge - 2, y));
    assert_eq!(on_edge, ("WResize".into(), plain));
    let (_, again) = look(&mut desk, (close.x + 4, y));
    assert_eq!(again, lit);
    above.detach();
    below.detach();
}

/// The place of an edge is the one that is seen, also on a scaled output.
// Mutation check: go by the pixels of the output.
#[test]
fn an_edge_is_where_it_is_seen_on_a_scaled_output() {
    let mut desk = Desk::new();
    let outputs = OutputManagerClient::outputs(&desk.comp.socket);
    let name = outputs[0].name.clone();
    OutputManagerClient::apply(&desk.comp.socket, &name, OutputChange::Scale(1.25));
    desk.settle();
    desk.size = desk.comp.output_size();
    assert_eq!(desk.size, (1024, 576), "control");
    let client = desk.map("a.app");
    let before = desk.frame("a.app");
    let (at, cursor) = spots(before)[7];
    desk.go(at);
    assert_eq!(desk.comp.cursor_shape(), cursor);
    desk.drag(at, (-30, -40));
    let is = desk.frame("a.app");
    let expected = rectangle(before.x, before.y, before.width - 30, before.height - 40);
    assert_eq!(is, expected);
    client.detach();
}

/// An X11 window has its grips beside it and not in it. They go to the front with it, and are
/// covered with it.
// Mutation checks: leave them where they are as it is raised; place them as those of a Wayland
// window; raise them above another window.
#[test]
fn an_x11_window_has_edges_too() {
    let _x11_guard = x11_test_guard();
    if !xwayland_on_path() {
        eprintln!("SKIP: Xwayland is not installed on this host");
        return;
    }
    let mut desk = Desk::new();
    let Some(display) = desk.comp.xwayland_display() else {
        eprintln!("SKIP: the compositor advertised no Xwayland DISPLAY");
        return;
    };
    let (conn, screen) = connect_with_retry(&display);
    let screen = conn.setup().roots[screen].clone();
    let win = map_managed_x11(&conn, &screen, 400, 300);
    let app = poll_for_window(&desk.comp, map_timeout()).expect("no window");
    let name = app.app_id.clone();
    desk.settle();
    desk.place(&name, (300, 150));
    let before = desk.frame(&name);
    for spot in 0..8 {
        let before = desk.frame(&name);
        let (at, cursor) = spots(before)[spot];
        desk.go(at);
        assert_eq!(desk.comp.cursor_shape(), cursor);
        desk.drag(at, (10, 10));
        assert_ne!(desk.frame(&name), before, "{cursor}");
    }
    let size = || {
        let geometry = conn.get_geometry(win).expect("ask").reply();
        let geometry = geometry.expect("a reply");
        (i32::from(geometry.width), i32::from(geometry.height))
    };
    let is = desk.frame(&name);
    assert_ne!(is, before);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while size() != (is.width, is.height - TITLE_BAR) {
        assert!(std::time::Instant::now() < deadline, "{:?}", size());
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    let mut other = desk.map("other.app");
    desk.place("other.app", (is.x + is.width - 100, is.y - 60));
    let edge = (is.x + is.width + 1, is.y + 100);
    desk.go(edge);
    assert_eq!(desk.comp.cursor_shape(), "Default", "covered");
    other.pump();
    let clicks = other.pointer_buttons().len();
    desk.drag(edge, (30, 0));
    other.pump();
    assert_eq!(other.pointer_buttons().len(), clicks + 2, "covered");
    assert_eq!(desk.frame(&name), is, "covered");
    desk.drag((is.x + 50, is.y + 10), (0, 0));
    assert!(desk.window(&name).focused);
    desk.go(edge);
    assert_eq!(desk.comp.cursor_shape(), "EResize", "in front again");
    desk.drag(edge, (30, 0));
    other.pump();
    assert_eq!(other.pointer_buttons().len(), clicks + 2);
    assert_eq!(desk.frame(&name).width, is.width + 30);
    other.detach();
}
