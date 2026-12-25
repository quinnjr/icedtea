//! The settings window under the harness compositor.
//!
//! This is `App::run`'s first `Role::Toplevel` surface (M5 spec §10's named
//! risk): every earlier `App::run` drove the gallery's layer surface.

mod support;

use std::time::{Duration, Instant};

// Reconciliation (Task 7): the placeholder Appearance page P1 shipped was a
// single label; the real page (drop-down, two spin buttons, three colour
// swatches, a wallpaper entry and its buttons/status row) takes noticeably
// longer to reach its first composited frame under the harness's headless
// backend — 20s left the window-mapped wait and the paint-settle wait each
// racing a real first paint that was landing at ~22-23s. Widened, not
// removed: the assertions are unchanged, only the budget they get.
const SETTLE: Duration = Duration::from_secs(45);

/// The server-side title bar `compositor/src/decoration.rs` reserves above a
/// window's content area, from the shared support module (was redeclared here).
use support::TITLE_BAR_HEIGHT;

/// Poll `comp`'s model until a window with `app_id` is mapped, returning its
/// frame geometry. The model row is only created on the wlr `mapped` signal,
/// which under this headless backend can trail the client's own layout (and
/// so its first probe report) by a visible amount.
fn wait_for_window(
    comp: &icedtea_harness::Compositor,
    app_id: &str,
    timeout: Duration,
) -> icedtea_contract::Rectangle {
    let deadline = Instant::now() + timeout;
    loop {
        let snap = comp.snapshot();
        if let Some(window) = snap.windows.iter().find(|w| w.app_id == app_id) {
            return window.geometry;
        }
        assert!(
            Instant::now() < deadline,
            "no window with app_id {app_id} ever mapped"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The window opens, paints, and the list of the pages navigates. While nothing is changed there
/// is no bar with an Apply that could be clicked; what it does on a changed model is in
/// `interaction.rs`.
///
/// Mutation checks: remove `.on_selected(Msg::PageSelected)` from `nav`; have the bar always.
#[test]
fn the_first_toplevel_app_run_paints_and_navigates() {
    let comp = icedtea_harness::Compositor::spawn();
    let mut shot = icedtea_harness::ScreencopyClient::spawn(&comp.socket);
    let background = {
        let frame = shot.capture();
        support::pixel_at(&frame, 1, 1).expect("the harness background is readable")
    };
    // Reconciled from the plan's literal ordering: `ui/tests/window_events.rs`
    // documents (on its own `VirtualPointerClient::spawn` call) that a
    // headless seat has no pointer capability until an input device shows
    // up, and a client that connects before one exists never calls
    // `wl_seat.get_pointer` for it — a click delivered afterwards is looked
    // up against that client's empty pointer list and silently dropped. The
    // pointer has to exist before `spawn_settings` connects.
    let mut pointer = icedtea_harness::VirtualPointerClient::spawn(&comp.socket);
    let app = support::spawn_settings_process(&comp);

    // 1. It painted: the first geometry block names the ids `view` builds.
    assert!(
        app.wait_line("probe root ", SETTLE).is_some(),
        "no probe block: the window never laid out\n{:?}",
        app.lines()
    );
    for id in ["nav", "pages", "appearance"] {
        assert!(
            app.point(id).is_some(),
            "#{id} is missing from the report\n{:?}",
            app.lines()
        );
    }

    // The model row (and so the window's screen position) only exists once
    // the wlr `mapped` signal has fired, which can lag the client's own
    // probe report; find out where the compositor actually put it before
    // asserting anything about what the screencopy shows or clicking it.
    // Probe points are window-local (surface) coordinates; a click (and a
    // screencopy pixel test) need the compositor's own coordinate space —
    // the window's frame origin, plus the server-side title bar strip this
    // app never opted out of (it never requests client-side decorations).
    let to_screen = |(x, y): (i32, i32)| {
        let geometry = wait_for_window(&comp, "org.icedtea.Settings", SETTLE);
        (geometry.x + x, geometry.y + TITLE_BAR_HEIGHT + y)
    };

    // Capture on a short poll: the toplevel can be mapped a frame or two
    // before the harness compositor actually composites its buffer into the
    // output the screencopy client reads.
    let paint_deadline = Instant::now() + SETTLE;
    let mut painted = false;
    while Instant::now() < paint_deadline {
        let frame = shot.capture();
        if support::paints_something_anywhere(&frame, background) {
            painted = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        painted,
        "the settings window painted nothing over the harness background"
    );

    for id in ["footer", "apply", "revert"] {
        assert!(app.point(id).is_none(), "nothing is changed: no #{id}");
    }

    // 2. The list navigates: click its last page.
    let displays_local = app.point("nav_displays").expect("it is laid out");
    let (displays_x, displays_y) = to_screen(displays_local);
    support::click_fixed(&mut pointer, displays_x, displays_y);
    assert!(
        app.wait_line("page displays", SETTLE).is_some(),
        "the list did not select the Displays page\n{:?}",
        app.lines()
    );
    // Waited for, not read once: `page displays` is written by the *fold*,
    // and the page's own probe points only exist after the render that
    // follows it. (Before the fix wave this assertion passed the moment the
    // app started, because the report published every stack page's
    // widgets — the hidden ones included — from the first frame. Now that
    // it publishes only what is displayed, this really does assert that the
    // Displays page came on screen.)
    //
    // Reconciliation (P4 Task 8): P1's stub page rooted itself at
    // `displays_page`; the real page P4 assembles roots at `displays` (both
    // the unavailable-explanation branch and the canvas/controls/footer
    // branch), so this probe id follows the rename.
    assert!(
        app.wait_line("probe displays ", SETTLE).is_some(),
        "the Displays page body never entered the tree\n{:?}",
        app.lines()
    );
}

/// The window that is made smaller by a corner of it stops at the least size, where all there is on
/// the page is within it, and another corner stays where it was.
// Mutation checks: do not say the least size; say half of it.
#[test]
fn a_resize_stops_at_the_least_size() {
    use icedtea_settings::app::MIN_SIZE;
    let comp = icedtea_harness::Compositor::spawn();
    let config = support::seeded_config_dir(|_| {});
    let report = tempfile::NamedTempFile::new().expect("report file");
    let mut pointer = icedtea_harness::VirtualPointerClient::spawn(&comp.socket);
    let _app = support::spawn_settings(
        &comp.socket,
        config.path(),
        "",
        "keybindings",
        report.path(),
    );
    let first = support::wait_for_prefix(report.path(), "alloc sidebar ", SETTLE);
    first.expect("the first frame");
    let was = support::wait_for_window(&comp);
    let (out_w, out_h) = comp.output_size();
    // Just outside, where a window with our title bar is held to be resized.
    let from = (was.x + was.width + 2, was.y + was.height + 2);
    let mut go = |(x, y): (i32, i32), is_down: Option<bool>| {
        for _ in 0..4 {
            pointer.motion_absolute(f64::from(x), f64::from(y), out_w as u32, out_h as u32);
            pointer.frame();
            pointer.pump();
            comp.settle();
        }
        if let Some(is_down) = is_down {
            pointer.button(icedtea_ui::wayland::BTN_LEFT, is_down);
            pointer.frame();
            pointer.pump();
            comp.settle();
        }
    };
    go(from, Some(true));
    go((was.x + 200, was.y + 200), None);
    go((was.x + 60, was.y + 60), Some(false));
    let least = (MIN_SIZE.0 as i32, MIN_SIZE.1 as i32 + TITLE_BAR_HEIGHT);
    let started = Instant::now();
    let now = loop {
        let now = support::wait_for_window(&comp);
        let all = support::latest_allocations(report.path());
        let page = all.get("keybindings").expect("the page");
        let is_drawn = page.x + page.width <= least.0 as f32;
        if ((now.width, now.height) == least && is_drawn) || started.elapsed() > SETTLE {
            break (now, page.x + page.width);
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!((now.0.x, now.0.y), (was.x, was.y));
    assert_eq!((now.0.width, now.0.height), least);
    assert_eq!(now.1, least.0 as f32, "the page ends where the window does");
}

/// The compositor is told how small the window may get, which is what a small screen has room for.
// Mutation check: do not say it.
#[test]
fn the_window_has_a_least_size() {
    let comp = icedtea_harness::Compositor::spawn();
    let config = tempfile::tempdir().expect("config dir");
    let report = config.path().join("report");
    let log = config.path().join("wire");
    let app = std::process::Command::new(env!("CARGO_BIN_EXE_icedtea-settings"))
        .env("WAYLAND_DISPLAY", &comp.socket)
        .env("WAYLAND_DEBUG", "client")
        .env("XDG_RUNTIME_DIR", icedtea_harness::runtime_dir())
        .env("XDG_CONFIG_HOME", config.path())
        .env(
            "ICEDTEA_REGISTRY_DB",
            support::registry_db_path(config.path()),
        )
        .env("DBUS_SESSION_BUS_ADDRESS", icedtea_harness::NO_SUCH_BUS)
        .env("ICEDTEA_PROBE_REPORT", &report)
        .stdout(std::process::Stdio::null())
        .stderr(std::fs::File::create(&log).expect("the log"))
        .spawn();
    let _app = support::Reaper(app.expect("the settings"));
    let _ = support::wait_for_window(&comp);
    let wire = std::fs::read_to_string(&log).expect("the log");
    let (width, height) = icedtea_settings::app::MIN_SIZE;
    let said = wire.lines().any(|line| {
        line.contains("set_min_size") && line.contains(&format!("({width}, {height})"))
    });
    let lines: Vec<&str> = wire
        .lines()
        .filter(|line| line.contains("xdg_toplevel"))
        .collect();
    assert!(said, "{lines:?}");
    let bars = icedtea_registry_schema::default_config()
        .appearance
        .bar_height
        + TITLE_BAR_HEIGHT;
    assert!(width <= 640 && height as i32 + bars <= 480);
}
