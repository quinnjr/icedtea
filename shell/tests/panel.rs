//! The panel, end to end: the real `view`/`update` on a real layer surface
//! under `icedtea_harness::Compositor`, driven by a virtual pointer, with the
//! command surface behind recording mocks.
//!
//! Replaces `tests/shell_gtk.rs`, which introspected a GTK widget tree in
//! its own process. Every coordinate here comes from the panel's own
//! `$ICEDTEA_PROBE_REPORT` (M5-D9), never from a literal.

mod support;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use icedtea_contract::WorkspaceInfo;
use icedtea_harness::{OutputChange, OutputManagerClient, TestClient, VirtualKeyboardClient};
use icedtea_shell::clipboard::ClipUpdate;
use icedtea_shell::panel::{self, Msg};
use icedtea_shell::taskbar::CompositorUpdate;
use icedtea_ui::gallery::Theme;
use support::{Panel, clip_entry, settled, settled_past, snapshot, win};

/// The scaffolding's own smoke test: booting `Panel` runs the real
/// `panel::view`/`update` on a layer surface under the harness compositor and
/// makes its geometry readable through `$ICEDTEA_PROBE_REPORT`.
///
/// Reconciliation (P5 Task 12). The brief's illustrative assertions —
/// `alloc bar`'s height field is `28` and its width is `>= 100` — did not
/// hold against the UI as Task 12 found it, and the finding was recorded
/// rather than papered over:
///
/// * `28` is the layer surface's committed height and exclusive zone
///   ([`panel::BAR_HEIGHT`]); the `alloc` line carries the laid-out **border
///   box** of the `#bar` node, which Task 12 measured at `32` (a 28px button
///   inside `#bar`'s then-`padding: 2px 6px`). Task 13's mandated fix
///   (`style.css`'s `#bar` rule) closed that gap, so this test's own
///   `alloc bar` line is `28` again by construction, not by assertion here —
///   `the_bar_spans_the_output_and_fits_its_surface` (below) is what
///   actually pins it.
/// * The layer surface *is* anchored left+right and spans the output — the
///   synthetic `root` the app fills reports its centre at the output centre
///   below. That `#bar` does too is for
///   `the_bar_spans_the_output_and_fits_its_surface` to pin.
///
/// What is asserted instead is exactly what proves the scaffolding, non-
/// vacuously: the panel joined *this* compositor (not the developer's live
/// session), opened its surface, filled it (root centred on the output), and
/// published a well-formed, per-id-addressable report.
#[test]
fn the_panel_opens_a_layer_surface_and_reports_its_geometry() {
    let panel = Panel::spawn(Theme::Dark);

    let bar = panel.wait_for("alloc bar ");
    let fields: Vec<&str> = bar.split_whitespace().collect();
    assert_eq!(
        fields.len(),
        6,
        "an alloc line is `alloc <id> x y w h`: {bar}"
    );
    assert_eq!(fields[0], "alloc");
    assert_eq!(fields[1], "bar");

    // The layer surface is anchored left+right, so the root the app stretches
    // to fill it spans the whole output: its centre is the output's centre.
    // This is the real "spans the output" fact the brief meant, read off the
    // node that actually fills the surface rather than the content box inside
    // it.
    let (root_x, _) = panel.point("root");
    let (out_w, _) = panel.output();
    assert_eq!(
        root_x,
        (out_w / 2) as i32,
        "an L+R-anchored layer surface spans the output, so its root centres on it: {bar}"
    );

    // Per-id lookup resolves a real box: the clip button is laid out and its
    // allocation is addressable by id — the mechanism every later gate reads.
    let (_, _, clip_w, clip_h) = panel.allocation("clip");
    assert!(
        clip_w > 0 && clip_h > 0,
        "the clip button has a real, non-empty box"
    );
}

/// Contract §3.6's re-expression of `shell_gtk.rs`, steps 1-4: the seed
/// snapshot, the `("focus", 1)` command, the surviving button after a close,
/// and the `"workspace"` entry -- asserted through the panel's own report and a
/// real pointer instead of a GTK tree walk and `emit_clicked`.
///
/// Coverage boundary (M5 finding #6): what this gate proves is the button
/// *ids*, their left-to-right order and their positions --- `labels_under`
/// returns the report's `window_<id>`/`ws_<id>` ids, not rendered label text
/// --- and that a click at a button's reported point reaches the command for
/// *that* id. The rendered label *text* (title, with the app-id fallback) is a
/// pure-function property of `view`, checked by the unit test
/// `panel::tests::a_window_button_is_labelled_by_title_then_app_id`; extending
/// the probe report to carry text is out of scope here, so the two tests
/// together are the label coverage.
#[test]
fn a_panel_click_reaches_the_command_surface() {
    let mut panel = Panel::spawn(Theme::Dark);

    // 1. Seed exactly what `shell_gtk.rs` seeded -- through the inbox, which
    //    is the path a real `GetState` reply takes.
    panel.send(Msg::Compositor(Arc::new(CompositorUpdate::Snapshot(
        snapshot(
            vec![win(1, "One"), win(2, "Two")],
            vec![WorkspaceInfo {
                id: 0,
                name: String::new(),
            }],
        ),
    ))));
    panel.wait_until(
        |lines| {
            lines.iter().any(|l| l.starts_with("alloc window_1 "))
                && lines.iter().any(|l| l.starts_with("alloc window_2 "))
        },
        "both window buttons appeared",
    );
    assert_eq!(
        panel.labels_under("windows", "window_"),
        vec!["window_1".to_string(), "window_2".to_string()],
        "two window buttons, in model order"
    );

    // 2. Click the button for window 1 and assert it reached `focus_window(1)`.
    // Retry with a fresh point each time: wlroots silently drops a button
    // with no focused surface, so under parallel load the 200ms settle in
    // `click_button` can lose the race to focus assignment — and a layout
    // shift between `point` and `click` misses the button the same silent
    // way. Both are transient; three attempts bound the total wait near the
    // old single 30s budget.
    panel.click_until_calls(
        "window_1",
        icedtea_ui::window::pointer::BTN_LEFT,
        |calls| calls.contains(&("focus".to_string(), 1)),
        "the click reached focus_window(1)",
    );

    // 3. Close window 1 and assert its button is gone.
    //
    // Reconciliation (P5 Task 13): the brief's sample checks
    // `!lines.iter().any(...)` over the *whole* report, but
    // `support::Panel`'s report is append-only across frames (see
    // `wait_for`'s doc comment) -- window 1's `alloc` line from the frame
    // that first drew it never leaves the file. The absence has to be read
    // off the *current* frame only, the same "latest wins" rule
    // `labels_under` already applies per id.
    panel.send(Msg::Compositor(Arc::new(CompositorUpdate::Closed(1))));
    panel.wait_until(
        |lines| {
            let last_frame = lines
                .iter()
                .rposition(|l| l.starts_with("frame "))
                .unwrap_or(0);
            !lines[last_frame..]
                .iter()
                .any(|l| l.starts_with("alloc window_1 "))
        },
        "window 1's button was dropped",
    );
    assert_eq!(
        panel.labels_under("windows", "window_"),
        vec!["window_2".to_string()],
        "the closed window's button is gone and the other survives"
    );

    // 4. Click workspace 0 in the workspaces' popup and assert a `workspace` entry.
    let (x, y) = panel.point("workspaces");
    panel.click(x, y);
    let (x, y) = panel.popup_point("ws_0");
    panel.click(x, y);
    panel.wait_for_calls(
        |calls| calls.contains(&("workspace".to_string(), 0)),
        "the workspace click reached set_workspace(0)",
    );
}

/// M5 Task 13, Part B (controller ruling on Task 12's review): `#bar` must
/// span the output like a taskbar, not collapse to a centred pill, and its
/// border box must not overflow the 28px layer-surface height
/// ([`panel::BAR_HEIGHT`]).
#[test]
fn the_bar_spans_the_output_and_fits_its_surface() {
    let panel = Panel::spawn(Theme::Dark);

    let (out_w, _) = panel.output();
    let out_w = out_w as i32;

    // The bar gets its width from a message (`Msg::SurfaceWidth`), a frame after
    // the first; `Panel::spawn` returns once it has it.
    let (_, _, bar_w, bar_h) = panel.allocation("bar");

    assert!(
        (bar_w - out_w).abs() <= 2,
        "the bar should span the output ({out_w}px) but was {bar_w}px wide"
    );
    assert!(
        bar_h <= panel::BAR_HEIGHT,
        "the bar's border box ({bar_h}px) must not overflow the {}px surface",
        panel::BAR_HEIGHT
    );
}

/// Task 14, gate 1: a middle-click on a `window_<id>` button reaches
/// `close_window(id)` — the taskbar wiring — and does *not* also fire a
/// spurious `focus_window(id)`. The old GTK test called `render` by hand and
/// never exercised the button-2 gesture; this drives it through the live panel.
///
/// The negative half is what P5-D11 (the `PointerState::observe` primary-button
/// gate) buys: before that fix, the middle release produced both the panel's
/// own `WindowPointerUp{BTN_MIDDLE}` → `close_window` *and* a stray
/// `EventKind::Click` → `focus_window`.
#[test]
fn middle_clicking_a_window_button_closes_it() {
    // mutation: drop the `PointerUp` BTN_LEFT guard in `observe` → the middle
    // release also fires `EventKind::Click` → `focus_window(id)` recorded →
    // the `!contains(("focus",id))` assert goes RED.
    let mut panel = Panel::spawn(Theme::Dark);
    panel.send(Msg::Compositor(Arc::new(CompositorUpdate::Snapshot(
        snapshot(
            vec![win(7, "Seven")],
            vec![WorkspaceInfo {
                id: 0,
                name: String::new(),
            }],
        ),
    ))));
    panel.click_until_calls(
        "window_7",
        icedtea_ui::window::pointer::BTN_MIDDLE,
        |calls| calls.contains(&("close".to_string(), 7)),
        "the middle click reached close_window(7)",
    );
    // Settle before the negative assertion: a stray `focus` from the same
    // release would land *after* the `close`, so poll until the recorded calls
    // stop growing rather than reading them the instant `close` appears.
    let mut settled = panel.wm_calls().len();
    loop {
        std::thread::sleep(std::time::Duration::from_millis(50));
        let now = panel.wm_calls().len();
        if now == settled {
            break;
        }
        settled = now;
    }
    assert!(
        !panel.wm_calls().contains(&("focus".to_string(), 7)),
        "a middle click must not also focus: {:?}",
        panel.wm_calls()
    );
}

/// Task 14, gate 2: a signal arriving while the panel is running — the
/// worker→inbox seam the GTK test could never reach, since it called `render`
/// by hand — re-renders the model. A `WindowOpened` pushed through the inbox
/// adds a live `window_<id>` button, and the freshly added button works: a
/// click on it reaches the command surface, which a clear-and-rebuild would
/// have silently broken by dropping the handler.
#[test]
fn a_window_opened_signal_through_the_inbox_adds_a_button() {
    // mutation: a clear-and-rebuild of the windows container on `Opened`
    // drops the new button's click handler → the final `wait_for_calls(focus,id)`
    // times out → RED.
    let mut panel = Panel::spawn(Theme::Dark);
    panel.send(Msg::Compositor(Arc::new(CompositorUpdate::Snapshot(
        snapshot(
            vec![win(1, "One")],
            vec![WorkspaceInfo {
                id: 0,
                name: String::new(),
            }],
        ),
    ))));
    panel.wait_for("alloc window_1 ");
    assert_eq!(
        panel.labels_under("windows", "window_"),
        vec!["window_1".to_string()]
    );

    // What `compositor_client`'s `WindowOpened` arm produces, arriving the way
    // the forward thread delivers it.
    panel.send(Msg::Compositor(Arc::new(CompositorUpdate::Opened(win(
        4, "Four",
    )))));
    panel.wait_for("alloc window_4 ");
    assert_eq!(
        panel.labels_under("windows", "window_"),
        vec!["window_1".to_string(), "window_4".to_string()],
        "an inbox signal must add a button without a rebuild of the bar"
    );

    // And the new button works: a click on it reaches the command surface,
    // which is what a clear-and-rebuild would have silently broken by
    // dropping the handler.
    panel.click_until_calls(
        "window_4",
        icedtea_ui::window::pointer::BTN_LEFT,
        |calls| calls.contains(&("focus".to_string(), 4)),
        "the freshly added button is live",
    );
}

/// Task 15, the clipboard popover gate: contract §3.6's steps 5-8. Open the
/// popover with a real click, assert two rows, activate row 0 and see
/// `("activate", 10)` on the mock, then dismiss with an outside click and see
/// the model let go — every row coordinate read off the popover's own probe
/// points (`Window::popup_probe_points`/`popup_position`, P5-D8), never a
/// literal, because M5-D9's window probe cannot see a second surface the
/// compositor may have slid.
///
/// Reconciliation (P5 Task 15). The brief wrote the dismissal and replacement
/// checks as whole-report `!any("popup ...")` scans, which assume a report
/// that forgets. `$ICEDTEA_PROBE_REPORT` is append-only (Task 11 moved its
/// writer into `App::run`), so the popover's *current* rows are a separate,
/// truncate-written file (`panel::write_popup_report`) that `support::Panel`
/// folds into `report()`; against that current-state view the brief's scans
/// hold as written.
#[test]
fn the_clipboard_popover_opens_pastes_and_dismisses() {
    let mut panel = Panel::spawn(Theme::Dark);
    panel.send(Msg::Compositor(Arc::new(CompositorUpdate::Snapshot(
        snapshot(
            vec![win(1, "One")],
            vec![WorkspaceInfo {
                id: 0,
                name: String::new(),
            }],
        ),
    ))));
    panel.send(Msg::Clip(Arc::new(ClipUpdate::History(vec![
        clip_entry(10, "copied text"),
        clip_entry(11, "second entry"),
    ]))));

    // Wait for the seeded layout to *converge* before reading `#clip`'s point,
    // not merely for an `alloc clip` line to exist. On the first, pre-snapshot
    // frame `#clip` is the only right-hand button and sits where `window_1`
    // will land once the snapshot renders and the surface width converges on
    // the output (`Msg::SurfaceWidth`'s one-frame round trip, per
    // `the_bar_spans_the_output_and_fits_its_surface`). Reading its point off
    // that stale frame and clicking there lands on `window_1` after the reflow
    // — the click reaches `focus_window(1)`, never `ClipButtonClicked`, and the
    // popover never opens. The converged frame is the one where `window_1` is
    // laid out (the snapshot landed) *and* `#bar` spans the output (the width
    // settled); `#clip` has taken its final x by then.
    let (out_w, _) = panel.output();
    let out_w = out_w as i32;
    panel.wait_until(
        |lines| {
            let window_1 = lines.iter().any(|l| l.starts_with("alloc window_1 "));
            let bar_spans = lines
                .iter()
                .rev()
                .find(|l| l.starts_with("alloc bar "))
                .and_then(|l| l.split_whitespace().nth(4).map(str::to_owned))
                .and_then(|w| w.parse::<f32>().ok())
                .is_some_and(|w| (w - out_w as f32).abs() <= 2.0);
            window_1 && bar_spans
        },
        "the seeded layout converged before reading #clip's point",
    );

    // 5. Open the popover and assert two rows.
    panel.open_clipboard("history_open_10");
    panel.wait_until(
        |lines| {
            lines
                .iter()
                .any(|l| l.starts_with("popup history_open_10 "))
                && lines
                    .iter()
                    .any(|l| l.starts_with("popup history_open_11 "))
        },
        "the popover opened with two rows",
    );

    // 6. Activate row 0 and assert it pasted entry 10.
    let (rx, ry) = panel.popup_point("history_open_10");
    panel.click(rx, ry);
    panel.wait_for_clip_calls(
        |calls| calls.contains(&("activate".to_string(), 10, false)),
        "activating row 0 reached activate(10)",
    );

    // The paste dismissed the popover: no popup lines remain.
    panel.wait_until(
        |lines| !lines.iter().any(|l| l.starts_with("popup ")),
        "the popover closed after a paste",
    );

    // 7. Reopen, replace the history underneath it, and assert one row — the
    //    open surface tracks the model (contract §6 P5-D2).
    panel.open_clipboard("history_open_10");
    panel.send(Msg::Clip(Arc::new(ClipUpdate::History(vec![clip_entry(
        12, "only",
    )]))));
    panel.wait_until(
        |lines| {
            lines
                .iter()
                .any(|l| l.starts_with("popup history_open_12 "))
                && !lines
                    .iter()
                    .any(|l| l.starts_with("popup history_open_10 "))
        },
        "the open popover followed the history update",
    );

    // 8. An outside click dismisses it, and the model lets go.
    let (ox, oy) = (panel.output().0 as i32 / 2, panel.output().1 as i32 - 20);
    panel.click(ox, oy);
    panel.wait_until(
        |lines| !lines.iter().any(|l| l.starts_with("popup ")),
        "an outside click dismissed the popover",
    );
    assert!(
        !panel.clip_calls().iter().any(|(a, _, _)| a == "clear"),
        "dismissing must not have pressed anything: {:?}",
        panel.clip_calls()
    );
}

/// The clipboard popover's search box can be typed in, though the panel takes
/// no keyboard itself: the popover borrows it from the focused window, which
/// sees none of the keys and has it back afterwards. Down goes to the entries.
#[test]
fn typing_in_the_clipboard_popover_searches_the_history() {
    /// `KEY_S`: only the second entry has one.
    const KEY_S: u32 = 31;
    const KEY_ENTER: u32 = 28;
    const KEY_DOWN: u32 = 108;
    let mut panel = Panel::spawn(Theme::Dark);
    let mut keyboard = VirtualKeyboardClient::spawn(&panel.compositor.socket);
    let mut window = TestClient::map_toplevel(&panel.compositor.socket, "editor", "editor");
    assert!(window.wait_until(TestClient::toplevel_has_keyboard));
    panel.send(Msg::Clip(Arc::new(ClipUpdate::History(vec![
        clip_entry(10, "copied text"),
        clip_entry(11, "second entry"),
    ]))));
    panel.open_clipboard("history_open_10");
    let (x, y) = panel.popup_point("clip_search");
    panel.click(x, y);
    assert!(
        window.wait_until(|w| !w.toplevel_has_keyboard()),
        "the popover did not take the keyboard"
    );
    let keys = window.key_events();
    keyboard.key_press(KEY_S);
    panel.wait_until(
        |lines| {
            let has = |row: &str| lines.iter().any(|l| l.starts_with(row));
            has("popup history_open_11 ") && !has("popup history_open_10 ")
        },
        "the search left only the entry that matches",
    );

    keyboard.key_press(KEY_DOWN);
    keyboard.key_press(KEY_ENTER);
    panel.wait_for_clip_calls(
        |calls| calls == [("activate".to_string(), 11, false)],
        "Down and Enter paste the entry that is left",
    );
    assert!(
        window.wait_until(TestClient::toplevel_has_keyboard),
        "the window did not get the keyboard back"
    );
    assert_eq!(window.key_events(), keys, "the window saw what was typed");
    window.detach();
}

/// The popover is on the screen whole, whatever was copied: every entry's buttons are
/// in one line down it, and "Clear" is in the middle. Typing searches from the start.
// Mutation check: lay a popup out at its content's width, or leave the focus out.
#[test]
fn a_long_clipboard_entry_does_not_widen_the_popover() {
    // "sec", which only the second entry has.
    const KEY_S: u32 = 31;
    const KEY_E: u32 = 18;
    const KEY_C: u32 = 46;
    for scale in [1.0, 1.25] {
        let mut panel = Panel::spawn_scaled(Theme::Dark, scale);
        let mut keyboard = VirtualKeyboardClient::spawn(&panel.compositor.socket);
        let long = "a sentence that goes on for much longer than the popover is wide ".repeat(4);
        panel.send(Msg::Clip(Arc::new(ClipUpdate::History(vec![
            clip_entry(10, &long),
            clip_entry(11, "second"),
        ]))));
        panel.open_clipboard("history_open_10");
        let width = panel.output().0 as i32;
        let x = |label: &str| panel.popup_point(label).0;
        assert!((x("clip_clear") - (width - 160)).abs() <= 1, "{scale}");
        for part in ["open", "pin", "del"] {
            let of = |id: u32| x(&format!("history_{part}_{id}"));
            assert_eq!(of(10), of(11), "{part} at {scale}");
        }
        let mut rest = ["open", "pin", "del"].map(|part| x(&format!("history_{part}_10")));
        rest.sort_unstable();
        let inside = width - 320 + 10..width - 10;
        assert!(
            rest.iter().all(|x| inside.contains(x)),
            "{rest:?} at {scale}"
        );
        shot(&mut panel, &format!("clipboard-{scale}"));

        // A short entry's text is at the left too.
        let frame = panel.capture_settled();
        let y = (f64::from(panel.popup_point("history_open_11").1) * scale) as u32;
        let left = (f64::from(width - 320) * scale) as u32;
        let ink = |x: &u32| support::pixel(&frame, *x, y).is_some_and(|(r, _, _)| r > 140);
        let first = (left..left + 320).find(ink).expect("the text");
        assert!(first < left + 20, "{} px in at {scale}", first - left);

        for key in [KEY_S, KEY_E, KEY_C] {
            keyboard.key_press(key);
        }
        panel.wait_until(
            |lines| {
                let has = |row: &str| lines.iter().any(|l| l.starts_with(row));
                has("popup history_open_11 ") && !has("popup history_open_10 ")
            },
            "typing searched without a click on the field",
        );
    }
}

/// Keep what `panel` looks like, for a person to look at, if there is a place for it.
fn shot(panel: &mut Panel, name: &str) {
    let Some(dir) = std::env::var_os("ICEDTEA_SHOTS") else {
        return;
    };
    support::write_ppm(
        &panel.capture_settled(),
        &std::path::Path::new(&dir).join(format!("{name}.ppm")),
    );
}

/// One notch of the wheel moves the list by a step that is worth it.
// Mutation check: scroll by what the compositor reports, 10 or 15.
#[test]
fn a_notch_of_the_wheel_scrolls_by_a_step() {
    use icedtea_ui::window::pointer::WHEEL_STEP;
    let mut panel = Panel::spawn(Theme::Dark);
    let entries = (10..60).map(|id| clip_entry(id, &format!("entry {id}")));
    panel.send(Msg::Clip(Arc::new(ClipUpdate::History(entries.collect()))));
    panel.open_clipboard("history_open_10");
    let (x, y) = panel.popup_point("history_open_12");
    panel.wheel(x, y);
    let want = y - WHEEL_STEP as i32;
    let at = |lines: &[String]| {
        let line = lines
            .iter()
            .rev()
            .find(|l| l.starts_with("popup history_open_12 "))?;
        line.split_whitespace().nth(3)?.parse::<f32>().ok()
    };
    panel.wait_until(
        |lines| at(lines).is_some_and(|y| (y - want as f32).abs() <= 1.0),
        "the list went on by one step",
    );
}

/// The bar is out of the way of a fullscreen window, to the eye and to the pointer,
/// and is back when that leaves fullscreen, or is on another workspace, or is closed.
// Mutation check: never hide it, or do not show it again.
#[test]
fn a_fullscreen_window_covers_the_bar() {
    use icedtea_harness::DbCommand;
    let mut panel = Panel::spawn(Theme::Dark);
    let window = TestClient::map_toplevel(&panel.compositor.socket, "video", "video");
    let id = panel.compositor.snapshot().windows[0].id;
    let (x, y, _, h) = panel.allocation("bar");
    let at = ((x + 10) as u32, (y + h / 2) as u32);
    let bar = panel.background();
    let shows = |panel: &mut Panel, bar_shows: bool, what: &str| {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            let found = support::pixel(&panel.capture(), at.0, at.1);
            if found.is_some_and(|found| support::same(found, bar)) == bar_shows {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let fullscreen = |panel: &Panel, on| panel.compositor.send(DbCommand::Fullscreen(id, on));
    let workspace = |panel: &Panel, n| panel.compositor.send(DbCommand::SetWorkspace(n));
    shows(&mut panel, true, "the bar, to begin with");
    fullscreen(&panel, true);
    shows(&mut panel, false, "hidden");
    let clicks = panel.wm_calls().len();
    let (sx, sy) = panel.point("clip");
    panel.click(sx, sy);
    assert_eq!(panel.wm_calls().len(), clicks, "the pointer finds it too");
    workspace(&panel, 1);
    shows(&mut panel, true, "back on another workspace");
    workspace(&panel, 0);
    shows(&mut panel, false, "hidden again");
    fullscreen(&panel, false);
    shows(&mut panel, true, "back out of fullscreen");
    fullscreen(&panel, true);
    shows(&mut panel, false, "hidden once more");
    drop(window);
    shows(&mut panel, true, "back when the window is gone");
}

/// The tooltip of a button is whole, on an output of any scale: as much room below its
/// text as above.
// Mutation check: floor a root with padding at the size of its surface.
#[test]
fn the_clipboard_tooltip_is_whole() {
    for scale in [1.0, 1.25] {
        let mut panel = Panel::spawn_scaled(Theme::Dark, scale);
        let before = panel.capture_settled();
        let (x, y) = panel.point("clip");
        panel.hover(x, y);
        std::thread::sleep(Duration::from_millis(1500));
        let after = panel.capture_settled();
        shot(&mut panel, &format!("tooltip-{scale}"));
        let px = |v: i32| (f64::from(v) * scale) as u32;
        // All below the bar that is new, and what of it is text.
        let mut rows = Vec::new();
        for y in px(panel::BAR_HEIGHT) + 1..px(panel::BAR_HEIGHT + 60) {
            let (mut new, mut text) = (false, false);
            for x in px(panel.output().0 as i32 - 120)..px(panel.output().0 as i32) {
                let now = support::pixel(&after, x, y).expect("inside");
                new |= Some(now) != support::pixel(&before, x, y);
                text |= now.0 > 200 && now.1 > 200 && now.2 > 200;
            }
            if new {
                rows.push(text);
            }
        }
        let above = rows.iter().take_while(|text| !**text).count();
        let below = rows.iter().rev().take_while(|text| !**text).count();
        assert!(rows.iter().any(|text| *text), "no tooltip at {scale}");
        assert!(
            above.abs_diff(below) <= 4,
            "{above} above, {below} below at {scale}"
        );
    }
}

/// A history longer than the popover scrolls: the arrow keys show where they
/// go, past the entries below the edge.
#[test]
fn the_arrow_keys_scroll_a_long_clipboard_history() {
    const KEY_ENTER: u32 = 28;
    const KEY_UP: u32 = 103;
    let mut panel = Panel::spawn(Theme::Dark);
    let mut keyboard = VirtualKeyboardClient::spawn(&panel.compositor.socket);
    let mut window = TestClient::map_toplevel(&panel.compositor.socket, "editor", "editor");
    assert!(window.wait_until(TestClient::toplevel_has_keyboard));
    let entries = (10..40).map(|id| clip_entry(id, &format!("entry {id}")));
    panel.send(Msg::Clip(Arc::new(ClipUpdate::History(entries.collect()))));
    panel.open_clipboard("history_open_10");
    let (_, clear) = panel.popup_point("clip_clear");
    let (_, last) = panel.popup_point("history_open_39");
    assert!(last > clear, "the history is not long enough for this");

    assert!(window.wait_until(|w| !w.toplevel_has_keyboard()));
    // Up from nothing is the last line, "Clear", and the next the last entry.
    keyboard.key_press(KEY_UP);
    keyboard.key_press(KEY_UP);
    panel.wait_until(
        |lines| {
            let at = |row: &str| {
                let line = lines.iter().rev().find(|l| l.starts_with(row))?;
                line.split_whitespace().nth(3)?.parse::<f32>().ok()
            };
            at("popup history_open_39 ").is_some_and(|y| y < clear as f32)
        },
        "the last entry scrolled into view",
    );
    keyboard.key_press(KEY_ENTER);
    panel.wait_for_clip_calls(
        |calls| calls == [("activate".to_string(), 39, false)],
        "Enter pastes the entry that was scrolled to",
    );
    window.detach();
}

/// Every widget the panel puts on screen paints something at rest.
///
/// The gallery gate's rule, applied to an app: sample each reported
/// allocation and require at least one pixel that is not the wallpaper. No
/// exemption list — an app widget that renders nothing is a bug, not a known
/// gap (spec §7).
fn panel_paints_every_probe_point_at_rest(theme: Theme) {
    let mut panel = Panel::spawn(theme);
    panel.send(Msg::Compositor(Arc::new(CompositorUpdate::Snapshot(
        snapshot(
            vec![win(1, "One"), win(2, "Two")],
            vec![
                WorkspaceInfo {
                    id: 0,
                    name: String::new(),
                },
                WorkspaceInfo {
                    id: 1,
                    name: "web".into(),
                },
            ],
        ),
    ))));
    for id in [
        "bar",
        "start",
        "workspaces",
        "windows",
        "clip",
        "window_1",
        "window_2",
    ] {
        panel.wait_for(&format!("alloc {id} "));
    }

    // The seeded layout must *converge* before it is sampled, not merely
    // exist: `#bar`'s own `Msg::SurfaceWidth` round trip
    // (`the_bar_spans_the_output_and_fits_its_surface`) takes one extra frame
    // beyond the snapshot's own, and until it lands `#workspaces`/`#windows`
    // report a stale, pre-reflow box. Waiting on `#bar`'s width, the same
    // signal the other gates in this file already wait on, is what makes the
    // rest-state check "at rest" rather than "mid-reflow".
    let (out_w, _) = panel.output();
    let out_w = out_w as i32;
    panel.wait_until(
        |lines| {
            lines
                .iter()
                .rev()
                .find(|l| l.starts_with("alloc bar "))
                .is_some_and(|l| {
                    let f: Vec<&str> = l.split_whitespace().collect();
                    let width: f32 = f[4].parse().unwrap_or(0.0);
                    (width - out_w as f32).abs() <= 2.0
                })
        },
        "the seeded layout converged before the rest-state sample",
    );

    let background = panel.background();
    // `capture_settled`, not `capture`: the report's own convergence and the
    // compositor actually presenting that layout are two different events
    // (see its doc comment) — a plain `capture` here caught the *previous*
    // frame's buttons in the *previous* frame's positions live.
    let frame = panel.capture_settled();
    // The report is append-only across frames (`wait_for`'s doc comment): an
    // id that moved during convergence carries one `alloc` line per frame it
    // changed in, and only the last one describes what is on screen now — the
    // same "latest wins" rule `labels_under` already applies per id. Reading
    // every line unfiltered would flag an id's own stale, pre-convergence box
    // (or a since-superseded one another widget now occupies) as blank.
    let mut latest: std::collections::HashMap<String, (i32, i32, i32, i32)> =
        std::collections::HashMap::new();
    for line in panel.report() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() != 6 || f[0] != "alloc" {
            continue;
        }
        latest.insert(
            f[1].to_string(),
            (
                f[2].parse().unwrap_or(0),
                f[3].parse().unwrap_or(0),
                f[4].parse().unwrap_or(0),
                f[5].parse().unwrap_or(0),
            ),
        );
    }
    let mut blank: Vec<String> = Vec::new();
    for (id, rect) in latest {
        if !support::paints_something(&frame, rect, background) {
            blank.push(format!("{id} at {rect:?}"));
        }
    }
    assert!(
        blank.is_empty(),
        "{}: these widgets painted nothing at rest: {blank:?}",
        theme.name()
    );
}

#[test]
fn panel_paints_every_probe_point_at_rest_in_the_light_theme() {
    panel_paints_every_probe_point_at_rest(Theme::Light);
}

#[test]
fn panel_paints_every_probe_point_at_rest_in_the_dark_theme() {
    panel_paints_every_probe_point_at_rest(Theme::Dark);
}

#[test]
fn panel_paints_every_probe_point_at_rest_in_the_high_contrast_theme() {
    panel_paints_every_probe_point_at_rest(Theme::HighContrast);
}

/// The focused and attention states are visible, not just set.
///
/// Finding F10: `taskbar::render` added both classes and nothing styled
/// either, so the compositor's focus and attention bits were invisible on the
/// bar. `style.css`'s left-accent gradients are what fixed that, and this is
/// what keeps them fixed — a CSS engine that silently dropped
/// `background-image: linear-gradient` on a button would pass every other test
/// in this file.
#[test]
fn a_focused_window_button_looks_different_from_an_unfocused_one() {
    let mut panel = Panel::spawn(Theme::Dark);
    panel.send(Msg::Compositor(Arc::new(CompositorUpdate::Snapshot(
        snapshot(
            vec![win(1, "One"), win(2, "Two")],
            vec![WorkspaceInfo {
                id: 0,
                name: String::new(),
            }],
        ),
    ))));
    panel.wait_for("alloc window_2 ");

    // The seeded layout must converge (the same `Msg::SurfaceWidth` round
    // trip `the_bar_spans_the_output_and_fits_its_surface` and the rest-state
    // gate above both wait on) before the "before" sample is taken -- a
    // sample caught mid-reflow would differ from the "after" one just from
    // the layout still settling, with or without the `focused` class ever
    // changing anything, and would make this gate pass for the wrong reason.
    let (out_w, _) = panel.output();
    let out_w = out_w as i32;
    panel.wait_until(
        |lines| {
            lines
                .iter()
                .rev()
                .find(|l| l.starts_with("alloc bar "))
                .is_some_and(|l| {
                    let f: Vec<&str> = l.split_whitespace().collect();
                    let width: f32 = f[4].parse().unwrap_or(0.0);
                    (width - out_w as f32).abs() <= 2.0
                })
        },
        "the seeded layout converged before the before/after sample",
    );

    let sample = |panel: &mut Panel, id: &str| -> (u8, u8, u8) {
        let (x, y, _, h) = panel.allocation(id);
        // `capture_settled`, not `capture`: see its doc comment -- a plain
        // capture here caught a stale, pre-convergence frame live, which
        // made "before" and "after" differ from layout settling alone.
        let frame = panel.capture_settled();
        // Two pixels in from the left edge: the accent stripe is 3px wide.
        support::pixel(&frame, (x + 1) as u32, (y + h / 2) as u32).expect("inside the frame")
    };
    let before = sample(&mut panel, "window_1");

    panel.send(Msg::Compositor(Arc::new(CompositorUpdate::Updated {
        id: 1,
        update: icedtea_contract::WindowUpdate {
            focused: Some(true),
            ..Default::default()
        },
    })));
    // The class change does not move anything, so wait on the pixel.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut after = before;
    while std::time::Instant::now() < deadline && support::same(after, before) {
        std::thread::sleep(std::time::Duration::from_millis(50));
        after = sample(&mut panel, "window_1");
    }
    assert!(
        !support::same(after, before),
        "the `focused` class must change what the button paints: {before:?} -> {after:?}"
    );
}

/// B1 Task 3: `spec()` honors `Appearance.bar_position` — a bottom config
/// anchors Left+Right+Bottom (never Top), a top config anchors
/// Left+Right+Top (never Bottom), and the exclusive zone is the identical
/// `BAR_HEIGHT` either way (only the anchored edge changes).
#[test]
fn spec_anchors_the_configured_edge_with_an_identical_exclusive_zone() {
    use icedtea_ui::window::Role;
    use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::Anchor;

    fn anchor_and_zone(bar_position: &str) -> (Anchor, i32) {
        match &panel::spec(bar_position).role {
            Role::Layer(layer) => (layer.anchor, layer.exclusive_zone),
            role => panic!("the panel must stay a layer surface, got {role:?}"),
        }
    }

    let (bottom_anchor, bottom_zone) = anchor_and_zone("bottom");
    assert!(
        bottom_anchor.contains(Anchor::Bottom),
        "a bottom bar anchors the bottom edge"
    );
    assert!(
        !bottom_anchor.contains(Anchor::Top),
        "a bottom bar must not also anchor the top edge"
    );
    assert!(
        bottom_anchor.contains(Anchor::Left) && bottom_anchor.contains(Anchor::Right),
        "a bottom bar still spans the output: {bottom_anchor:?}"
    );

    let (top_anchor, top_zone) = anchor_and_zone("top");
    assert!(
        top_anchor.contains(Anchor::Top),
        "a top bar anchors the top edge"
    );
    assert!(
        !top_anchor.contains(Anchor::Bottom),
        "a top bar must not also anchor the bottom edge"
    );
    assert!(
        top_anchor.contains(Anchor::Left) && top_anchor.contains(Anchor::Right),
        "a top bar still spans the output: {top_anchor:?}"
    );

    assert_eq!(
        bottom_zone,
        panel::BAR_HEIGHT,
        "the exclusive zone is BAR_HEIGHT on a bottom bar"
    );
    assert_eq!(
        top_zone,
        panel::BAR_HEIGHT,
        "the exclusive zone is the identical BAR_HEIGHT on a top bar"
    );
}

/// A height that is chosen is that of the bar at once, and windows make way for it, and take the
/// room back.
// Mutation checks: do not ask the compositor in `frame_hook`; leave the exclusive zone; do not
// give the buttons the height in `view`.
#[test]
fn the_bar_is_as_high_as_was_chosen() {
    use icedtea_harness::DbCommand;
    let mut panel = Panel::spawn(Theme::Dark);
    let _window = TestClient::map_toplevel(&panel.compositor.socket, "notes", "notes");
    let id = panel.compositor.snapshot().windows[0].id;
    panel.compositor.send(DbCommand::Maximize(id, true));
    // This one floats, nearer to the top than the bar gets high, and is not to be behind it.
    let _other = TestClient::map_toplevel(&panel.compositor.socket, "mail", "mail");
    panel.send(Msg::Compositor(Arc::new(CompositorUpdate::Snapshot(
        snapshot(vec![win(1, "Terminal")], Vec::new()),
    ))));
    let bar = panel.background();
    let x = panel.output().0 / 2;
    let gap = icedtea_registry_schema::default_config()
        .appearance
        .snap_gap;
    for height in [panel::BAR_HEIGHT, 96, 40, panel::BAR_HEIGHT] {
        panel.send(Msg::BarHeightChanged(height));
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            let frame = panel.capture();
            let shows = |y: i32| {
                let found = support::pixel(&frame, x, y as u32).expect("inside");
                support::same(found, bar)
            };
            let windows = panel.compositor.snapshot().windows;
            let top = |name: &str| {
                let window = windows.iter().find(|it| it.app_id == name);
                window.expect("it is there").geometry.y
            };
            let (window, other) = (top("notes"), top("mail"));
            let fills = |id: &str| {
                let (_, y, _, h) = panel.allocation(id);
                (y, h) == (0, height)
            };
            let (x, _, width, _) = panel.allocation("clip");
            let is_there = ["bar", "start", "window_1", "clip"].into_iter().all(fills)
                && panel.allocation("start").0 <= 4
                && x + width >= panel.output().0 as i32 - 4
                && shows(height - 1)
                && !shows(height)
                && window == height + gap
                && other >= height;
            if is_there {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{height}: the bar is {:?}, and the windows at {window} and {other}",
                panel.allocation("bar")
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Nothing happening, the panel shows the same thing and commits nothing: a
/// repaint per frame callback is a core kept busy for as long as the session.
#[test]
fn an_idle_panel_stops_committing() {
    for theme in [Theme::Light, Theme::Dark] {
        let panel = Panel::spawn(theme);
        let before = settled(panel.commits());
        panel.send(Msg::Compositor(Arc::new(CompositorUpdate::Snapshot(
            snapshot(vec![win(1, "Terminal"), win(2, "Editor")], Vec::new()),
        ))));
        let commits = settled_past(panel.commits(), before);
        std::thread::sleep(Duration::from_secs(1));
        assert_eq!(
            panel.commits().load(Ordering::Relaxed),
            commits,
            "an idle {theme:?} panel committed again"
        );
    }
}

/// The screen has less room at a larger scale: what is open at its edge moves back onto it.
// Mutation check: have it placed as a menu is.
#[test]
fn the_open_clipboard_stays_on_the_screen_at_a_larger_scale() {
    let mut panel = Panel::spawn_scaled(Theme::Dark, 1.25);
    panel.open_clipboard("clip_search");
    let half = f64::from(panel::POPOVER_SIZE.0) / 2.0;
    let right = |lines: &[String]| {
        let line = lines
            .iter()
            .rev()
            .find(|l| l.starts_with("popup clip_search "));
        let x = line.and_then(|l| l.split_whitespace().nth(2)?.parse::<f64>().ok());
        x.map(|x| x + half)
    };
    let width = f64::from(panel.output().0);
    panel.wait_until(
        |lines| right(lines).is_some_and(|x| (x - width).abs() <= 1.0),
        "it is at the edge",
    );
    let socket = &panel.compositor.socket;
    let output = OutputManagerClient::outputs(socket).remove(0);
    OutputManagerClient::apply(socket, &output.name, OutputChange::Scale(1.5));
    let width = (width * 1.25 / 1.5).floor();
    panel.wait_until(
        |lines| right(lines).is_some_and(|x| (x - width).abs() <= 1.0),
        "it is at the edge that there is now",
    );
}
