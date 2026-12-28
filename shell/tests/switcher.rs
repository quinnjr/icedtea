//! The workspaces button and its popup, end to end: the real panel under the harness
//! compositor, with a pointer and a keyboard.

mod support;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use icedtea_contract::{Rectangle, ScreenLayout, WindowId, WindowInfo, WorkspaceInfo};
use icedtea_harness::{OutputChange, TestClient, VirtualKeyboardClient};
use icedtea_shell::clipboard::ClipUpdate;
use icedtea_shell::panel::Msg;
use icedtea_shell::taskbar::CompositorUpdate;
use icedtea_ui::gallery::Theme;
use support::{Panel, clip_entry, settled, settled_past, snapshot, win};

const KEY_ESC: u32 = 1;
const KEY_3: u32 = 4;
const KEY_ENTER: u32 = 28;
const KEY_RIGHT: u32 = 106;
const KEY_DOWN: u32 = 108;

fn at(x: i32, y: i32, width: i32, height: i32) -> Rectangle {
    Rectangle {
        x,
        y,
        width,
        height,
    }
}

fn window(id: u32, workspace: u32, geometry: Rectangle) -> WindowInfo {
    let apps = ["web", "files", "editor", "terminal", "mail"];
    WindowInfo {
        app_id: apps[id as usize % apps.len()].to_string(),
        workspace,
        geometry,
        focused: id == 1,
        ..win(id, &format!("Window {id}"))
    }
}

/// Have `screens` be what whoever asks for the layout is told.
fn answer(panel: &Panel, screens: &[Rectangle]) {
    *panel.layout.answer.lock().unwrap() = Some(ScreenLayout {
        screens: screens.to_vec(),
        stack: [2, 1, 3, 4, 5, 6, 7, 8].map(WindowId).to_vec(),
    });
}

/// `count` workspaces, with some windows on the first ones, and the layout of `screens`.
fn seed(panel: &Panel, count: u32, screens: &[Rectangle]) {
    let names = ["Main", "Web", "Work", "Music"];
    let workspaces = (0..count).map(|id| WorkspaceInfo {
        id,
        name: names.get(id as usize).copied().unwrap_or("").to_string(),
    });
    let (w, h) = (screens[0].width, screens[0].height);
    let mut windows = vec![
        window(1, 0, at(w / 2, h / 8, w * 2 / 5, h * 3 / 5)),
        window(2, 0, at(w / 20, h / 10, w * 3 / 5, h * 3 / 5)),
        window(3, 1, at(0, 28, w, h - 28)),
        window(4, 2, at(0, 28, w / 2, h - 28)),
        window(5, 2, at(w / 2, 28, w / 2, h - 28)),
        window(6, 2, at(w / 3, h / 3, w / 8, h / 8)),
        window(7, 3, at(0, 0, w, h)),
    ];
    if let Some(second) = screens.get(1) {
        windows.push(window(8, 0, at(second.x + 200, 100, 600, 400)));
    }
    windows[6].minimized = true;
    windows.retain(|w| w.workspace < count);
    answer(panel, screens);
    let seed = snapshot(windows, workspaces.collect());
    let before = settled(panel.commits());
    panel.send(Msg::Compositor(Arc::new(CompositorUpdate::Snapshot(seed))));
    let _ = settled_past(panel.commits(), before);
}

fn own_screen(panel: &Panel) -> Rectangle {
    let (w, h) = panel.output();
    at(0, 0, w as i32, h as i32)
}

fn open(panel: &mut Panel) {
    let (x, y) = panel.point("workspaces");
    panel.click(x, y);
    panel.wait_for("popup ws_0 ");
}

fn wait_until_closed(panel: &Panel) {
    panel.wait_until(
        |lines| !lines.iter().any(|l| l.starts_with("popup ")),
        "the popup closed",
    );
}

fn shot(panel: &mut Panel, name: &str) {
    let Some(dir) = std::env::var_os("ICEDTEA_SHOTS") else {
        return;
    };
    let file = std::path::Path::new(&dir).join(format!("{name}.ppm"));
    support::write_ppm(&panel.capture_settled(), &file);
}

/// By keyboard: it is with the workspace shown, the arrows move it, Enter goes there, a digit
/// goes to its tile, and Escape only closes. The window has the keyboard back each time.
// Mutation check: focus nothing as it opens; keep the cursor in place as it moves; go by the id.
#[test]
fn the_workspaces_popup_works_by_keyboard() {
    let mut panel = Panel::spawn(Theme::Dark);
    let mut keyboard = VirtualKeyboardClient::spawn(&panel.compositor.socket);
    let mut editor = TestClient::map_toplevel(&panel.compositor.socket, "editor", "editor");
    assert!(editor.wait_until(TestClient::toplevel_has_keyboard));
    let screen = own_screen(&panel);
    seed(&panel, 6, &[screen]);
    let own = |id| ("workspace".to_string(), id);

    open(&mut panel);
    assert!(editor.wait_until(|w| !w.toplevel_has_keyboard()));
    keyboard.key_press(KEY_ESC);
    wait_until_closed(&panel);
    assert!(editor.wait_until(TestClient::toplevel_has_keyboard));
    assert!(panel.wm_calls().is_empty(), "{:?}", panel.wm_calls());

    // Two rows of three.
    for (keys, id) in [
        (&[KEY_ENTER][..], 0),
        (&[KEY_RIGHT, KEY_ENTER], 1),
        (&[KEY_RIGHT, KEY_DOWN, KEY_ENTER], 4),
        (&[KEY_3], 2),
    ] {
        panel.wm.calls.lock().unwrap().clear();
        open(&mut panel);
        assert!(editor.wait_until(|w| !w.toplevel_has_keyboard()));
        for key in keys {
            keyboard.key_press(*key);
        }
        panel.wait_for_calls(|calls| calls == [own(id)], "the keys went to its workspace");
        wait_until_closed(&panel);
        assert!(editor.wait_until(TestClient::toplevel_has_keyboard));
    }
    editor.detach();
}

/// The keyboard is on a tile whose workspace goes: it is on the one that is shown then.
// Mutation check: leave it where it was.
#[test]
fn a_workspace_that_goes_does_not_take_the_keyboard_along() {
    let mut panel = Panel::spawn(Theme::Dark);
    let mut keyboard = VirtualKeyboardClient::spawn(&panel.compositor.socket);
    let screen = own_screen(&panel);
    seed(&panel, 4, &[screen]);
    open(&mut panel);
    keyboard.key_press(KEY_RIGHT);
    let commits = settled(panel.commits());
    let left = [0, 2, 3].map(|id| WorkspaceInfo {
        id,
        name: String::new(),
    });
    let list = CompositorUpdate::WorkspaceList(left.to_vec());
    panel.send(Msg::Compositor(Arc::new(list)));
    let _ = settled_past(panel.commits(), commits);
    keyboard.key_press(KEY_ENTER);
    let want = [("workspace".to_string(), 0)];
    panel.wait_for_calls(|calls| calls == want, "Enter goes to the one that is shown");
}

/// A click beside it closes it, as does one on its button.
#[test]
fn a_click_elsewhere_closes_the_workspaces_popup() {
    let mut panel = Panel::spawn(Theme::Dark);
    let screen = own_screen(&panel);
    seed(&panel, 4, &[screen]);
    let (x, y) = panel.point("workspaces");
    // Beside what is written on it.
    let (left, top, ..) = panel.allocation("workspaces");
    let button = |panel: &mut Panel| {
        let frame = panel.capture_settled();
        support::pixel(&frame, left as u32 + 5, top as u32 + 5).expect("on it")
    };
    let elsewhere = (screen.width - 100, screen.height - 100);
    panel.hover(elsewhere.0, elsewhere.1);
    let at_rest = button(&mut panel);
    open(&mut panel);
    panel.hover(elsewhere.0, elsewhere.1);
    assert!(!support::same(button(&mut panel), at_rest), "it is lit");
    panel.click(x, y);
    wait_until_closed(&panel);
    panel.hover(elsewhere.0, elsewhere.1);
    assert!(support::same(button(&mut panel), at_rest));
    open(&mut panel);
    panel.click(screen.width - 20, screen.height - 20);
    wait_until_closed(&panel);
    // One at a time: the clipboard's opens in its place.
    open(&mut panel);
    let (x, y) = panel.point("clip");
    panel.click(x, y);
    panel.wait_for("popup clip_clear ");
    assert!(!panel.popup_report().iter().any(|l| l.contains(" ws_")));
}

/// The pixels show the windows in their places, and follow them. Nothing is asked or drawn
/// while it is closed, or while it is open and nothing happens.
// Mutation check: do not sync the popup with the model; ask with the snapshot; draw windows at
// the tile's corner.
#[test]
fn the_miniatures_show_the_windows_and_an_idle_popup_nothing_new() {
    let mut panel = Panel::spawn(Theme::Dark);
    let screen = own_screen(&panel);
    seed(&panel, 4, &[screen]);
    let asked = |panel: &Panel| panel.layout.asked.load(Ordering::SeqCst);
    assert_eq!(asked(&panel), 0, "closed");
    open(&mut panel);
    // The third tile: windows on both halves, so its left and right quarter are of one colour,
    // which that of the empty fourth is not.
    let colour = |panel: &mut Panel, tile: &str, dx: i32| {
        let (x, y) = panel.popup_point(tile);
        let frame = panel.capture_settled();
        support::pixel(&frame, (x + dx) as u32, (y - 40) as u32).expect("inside")
    };
    let window_colour = colour(&mut panel, "ws_2", -80);
    let screen_colour = colour(&mut panel, "ws_3", -80);
    assert!(!support::same(window_colour, screen_colour));
    assert!(support::same(colour(&mut panel, "ws_2", 80), window_colour));

    let commits = settled(panel.commits());
    let questions = asked(&panel);
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(panel.commits().load(Ordering::Relaxed), commits, "idle");
    assert_eq!(asked(&panel), questions, "idle");

    // It moves away from the left.
    let update = icedtea_contract::WindowUpdate {
        geometry: Some(at(screen.width * 3 / 4, 28, 100, 100)),
        ..Default::default()
    };
    panel.send(Msg::Compositor(Arc::new(CompositorUpdate::Updated {
        id: 4,
        update,
    })));
    let _ = settled_past(panel.commits(), commits);
    assert!(support::same(
        colour(&mut panel, "ws_2", -80),
        screen_colour
    ));
    assert_eq!(asked(&panel), questions, "its place came along");
}

/// A compositor that hangs, or does not know the question, holds nothing up.
// Mutation check: open with the answer alone.
#[test]
fn without_a_layout_the_popup_opens_all_the_same() {
    let mut panel = Panel::spawn(Theme::Dark);
    let screen = own_screen(&panel);
    seed(&panel, 3, &[screen]);
    *panel.layout.answer.lock().unwrap() = None;
    for hangs in [false, true] {
        panel.layout.hangs.store(hangs, Ordering::SeqCst);
        open(&mut panel);
        shot(&mut panel, &format!("no-layout-{hangs}"));
        let (x, y) = panel.popup_point("ws_1");
        panel.click(x, y);
        wait_until_closed(&panel);
    }
    assert_eq!(panel.wm_calls().len(), 2);
}

/// The popup is on the screen as a whole, and each tile in it can be reached, however many
/// there are and at any scale.
// Mutation check: take no notice of the screen's height.
#[test]
fn the_workspaces_popup_fits_the_screen() {
    for (scale, count) in [
        (1.0, 1),
        (1.0, 4),
        (1.0, 12),
        (1.0, 40),
        (2.0, 4),
        (2.0, 12),
    ] {
        let mut panel = Panel::spawn_scaled(Theme::Dark, scale);
        let mut keyboard = VirtualKeyboardClient::spawn(&panel.compositor.socket);
        let screen = own_screen(&panel);
        seed(&panel, count, &[screen]);
        open(&mut panel);
        shot(&mut panel, &format!("popup-{count}-at-{scale}"));
        let (x, y) = panel.popup_point("switcher_scroller");
        assert!(x > 0 && y > 28 && x < screen.width && y < screen.height);
        for _ in 0..count {
            keyboard.key_press(KEY_DOWN);
        }
        for _ in 0..6 {
            keyboard.key_press(KEY_RIGHT);
        }
        let last = format!("popup ws_{} ", count - 1);
        panel.wait_until(
            |lines| {
                let line = lines.iter().rev().find(|l| l.starts_with(&last));
                let y = line.and_then(|l| l.split_whitespace().nth(3)?.parse::<f32>().ok());
                y.is_some_and(|y| y < screen.height as f32)
            },
            "the last tile came into view",
        );
        keyboard.key_press(KEY_ENTER);
        let want = [("workspace".to_string(), count - 1)];
        panel.wait_for_calls(|calls| calls == want, "Enter went to the last one");
    }
    // Two screens are one desk.
    let mut panel = Panel::spawn(Theme::Dark);
    let screen = own_screen(&panel);
    let second = at(screen.width, 0, 1920, 1080);
    seed(&panel, 4, &[screen, second]);
    open(&mut panel);
    shot(&mut panel, "popup-two-screens");
}

/// Workspaces come and go while it is open: it is as large as they are, each time.
// Mutation check: keep the size it was opened with; fit the tiles alone.
#[test]
fn the_open_popup_grows_and_shrinks_with_the_workspaces() {
    let mut panel = Panel::spawn(Theme::Dark);
    let screen = own_screen(&panel);
    seed(&panel, 3, &[screen]);
    open(&mut panel);
    let _ = settled(panel.commits());
    let first = panel.popup_point("switcher_scroller");
    for (count, rows) in [(6, 2), (3, 1), (12, 3), (4, 1), (3, 1)] {
        let list = (0..count).map(|id| WorkspaceInfo {
            id,
            name: String::new(),
        });
        let list = CompositorUpdate::WorkspaceList(list.collect());
        let before = settled(panel.commits());
        panel.send(Msg::Compositor(Arc::new(list)));
        let _ = settled_past(panel.commits(), before);
        shot(&mut panel, &format!("resized-to-{count}"));
        let (_, middle) = panel.popup_point("switcher_scroller");
        // A row is 158 high with its gap, of which the middle moves by half.
        assert_eq!(middle - first.1, (rows - 1) * 79, "{count} workspaces");
        let (_, last) = panel.popup_point(&format!("ws_{}", count - 1));
        assert!(last < middle * 2 - 28, "the last of {count} is in it");
    }
    assert_eq!(panel.popup_point("switcher_scroller"), first);
}

/// The ring is where the keyboard is: on the tile, also after an arrow that leads nowhere, and
/// not on the button of the bar once a window has the keyboard back.
// Mutation check: leave the ring on the button; hide it with the arrow.
#[test]
fn the_ring_is_where_the_keyboard_is() {
    let mut panel = Panel::spawn(Theme::Dark);
    let mut keyboard = VirtualKeyboardClient::spawn(&panel.compositor.socket);
    let mut editor = TestClient::map_toplevel(&panel.compositor.socket, "editor", "editor");
    assert!(editor.wait_until(TestClient::toplevel_has_keyboard));
    let screen = own_screen(&panel);
    seed(&panel, 2, &[screen]);
    let (left, top, width, height) = panel.allocation("workspaces");
    let button = |panel: &mut Panel| {
        panel.hover(screen.width / 2, screen.height - 20);
        let _ = settled(panel.commits());
        let frame = panel.capture_settled();
        let points = (left..left + width).flat_map(|x| (top..top + height).map(move |y| (x, y)));
        points
            .map(|(x, y)| support::pixel(&frame, x as u32, y as u32).expect("on it"))
            .collect::<Vec<_>>()
    };
    let at_rest = button(&mut panel);
    open(&mut panel);
    assert!(editor.wait_until(|w| !w.toplevel_has_keyboard()));
    keyboard.key_press(KEY_RIGHT);
    let _ = settled(panel.commits());
    let (x, y) = panel.popup_point("ws_1");
    let tile = |panel: &mut Panel| {
        let frame = panel.capture_settled();
        (x - 110..x + 110)
            .map(|x| support::pixel(&frame, x as u32, y as u32).expect("on it"))
            .collect::<Vec<_>>()
    };
    let ringed = tile(&mut panel);
    keyboard.key_press(KEY_RIGHT);
    let _ = settled(panel.commits());
    assert_eq!(tile(&mut panel), ringed, "the ring stays at the edge");
    keyboard.key_press(KEY_ENTER);
    wait_until_closed(&panel);
    assert!(editor.wait_until(TestClient::toplevel_has_keyboard));
    assert!(button(&mut panel) == at_rest, "the button shows a ring");
    editor.detach();
}

/// It stands above a bar at the bottom of the screen, and still at its button.
#[test]
fn the_workspaces_popup_is_above_a_bar_at_the_bottom() {
    let (dark, light) = ((0x24, 0x24, 0x24), (0xff, 0xff, 0xff));
    for (theme, scale, popup) in [
        (Theme::Dark, 1.0, dark),
        (Theme::Dark, 2.0, dark),
        (Theme::Light, 1.0, light),
        (Theme::Light, 2.0, light),
    ] {
        let mode = if popup == dark { "dark" } else { "light" };
        let mut panel = Panel::spawn_at("bottom", theme, scale);
        let screen = own_screen(&panel);
        seed(&panel, 4, &[screen]);
        shot(&mut panel, &format!("bar-{mode}-at-{scale}"));
        let (x, y) = panel.point("workspaces");
        panel.click(x, screen.height - 28 + y);
        panel.wait_for("popup ws_0 ");
        shot(&mut panel, &format!("bottom-{mode}-at-{scale}"));
        let frame = panel.capture_settled();
        let factor = scale as i32;
        let at = |x: i32, y: i32| {
            support::pixel(&frame, (x * factor) as u32, (y * factor) as u32).expect("on it")
        };
        let left = x - 20;
        let above = screen.height - 28 - 6;
        assert!(support::same(at(left, above), popup), "at {scale}");
        if popup == light {
            // The dark one is much like the desktop.
            assert!(!support::same(at(left, 6), popup), "off the other edge");
        }
    }
}

/// Seed the panel for two screens like its own, with something to paste.
fn seed_two(panel: &Panel) {
    seed(panel, 4, &two_screens(panel));
    let copied = vec![clip_entry(1, "copied")];
    panel.send(Msg::Clip(Arc::new(ClipUpdate::History(copied))));
}

fn two_screens(panel: &Panel) -> [Rectangle; 2] {
    let screen = own_screen(panel);
    let second = at(screen.width, 0, screen.width, screen.height);
    [screen, second]
}

/// Where in the popup what has a name is. The windows in the miniatures have none, and are where
/// they were seeded.
fn placed(lines: &[String]) -> Vec<String> {
    let names = ["root", "switcher", "ws_", "clip", "history"];
    let is_named = |line: &&String| {
        let name = line.strip_prefix("popup ");
        name.is_some_and(|name| names.iter().any(|it| name.starts_with(it)))
    };
    lines.iter().filter(is_named).cloned().collect()
}

/// Open what is at that button of the bar.
fn open_at(panel: &mut Panel, id: &str) {
    if id == "clip" {
        panel.open_clipboard("clip_search");
    } else {
        open(panel);
    }
}

/// What is open at the bar closes as the output gets another scale, whether the bar has another
/// width then or not. The window has the keyboard back. What is opened after that is as it is on
/// an output that was like that from the start.
// Mutation checks: do not say that the bar has changed; go by the width alone.
#[test]
fn the_bars_popups_close_as_the_scale_changes() {
    let changes = [
        (1.25, OutputChange::Scale(1.5), 1.5),
        (1.5, OutputChange::Scale(1.25), 1.25),
        (1.0, OutputChange::ResizeScaled(2560, 1440, 2.0), 1.0),
    ];
    for (before, change, like) in changes {
        for id in ["clip", "workspaces"] {
            // First, and gone again: there can be one compositor at a time.
            let (output, want) = {
                let mut other = Panel::spawn_scaled(Theme::Dark, like);
                seed_two(&other);
                open_at(&mut other, id);
                let _ = settled(other.commits());
                (other.output(), placed(&other.report()))
            };
            assert!(want.len() > 1, "{want:?}");

            let mut panel = Panel::spawn_scaled(Theme::Dark, before);
            let socket = &panel.compositor.socket;
            let _keyboard = VirtualKeyboardClient::spawn(socket);
            let mut editor = TestClient::map_toplevel(socket, "editor", "editor");
            assert!(editor.wait_until(TestClient::toplevel_has_keyboard));
            seed_two(&panel);
            open_at(&mut panel, id);
            assert!(editor.wait_until(|w| !w.toplevel_has_keyboard()));
            panel.change_output(change);
            wait_until_closed(&panel);
            assert!(editor.wait_until(TestClient::toplevel_has_keyboard));

            assert_eq!(panel.output(), output, "{change:?}");
            answer(&panel, &two_screens(&panel));
            open_at(&mut panel, id);
            panel.wait_until(
                |lines| placed(lines) == want,
                &format!("{id} is as for {like} from the start after {change:?}: {want:?}"),
            );
            assert!(editor.wait_until(|w| !w.toplevel_has_keyboard()));
            editor.detach();
        }
    }
}

/// The bar shows something else, and is told of the same screens again: what is open stays.
// Mutation check: have each frame of the bar be a change of it.
#[test]
fn the_bars_popups_stay_as_the_bar_shows_something_else() {
    for id in ["clip", "workspaces"] {
        let mut panel = Panel::spawn(Theme::Dark);
        seed_two(&panel);
        open_at(&mut panel, id);
        let _ = settled(panel.commits());
        let shown = panel.popup_report();
        assert!(!shown.is_empty());
        for title in ["One", "Another", "A third"] {
            let before = settled(panel.commits());
            let screens = CompositorUpdate::ScreensChanged;
            panel.send(Msg::Compositor(Arc::new(screens)));
            panel.send(Msg::Tick);
            let update = icedtea_contract::WindowUpdate {
                title: Some(title.to_string()),
                ..Default::default()
            };
            let id = 1;
            let update = CompositorUpdate::Updated { id, update };
            panel.send(Msg::Compositor(Arc::new(update)));
            let _ = settled_past(panel.commits(), before);
            assert_eq!(panel.popup_report(), shown, "{title}");
        }
        assert_eq!(panel.compositor.popups_dismissed(), 0);
    }
}
