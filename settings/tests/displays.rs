//! The Displays page's gates: rest-state paint, drag-to-snap, drop-down fit.

#[path = "support/displays.rs"]
mod support;

use std::time::Duration;

use support::{REACT, SettingsDriver, TEST_THEME};

/// Every id the Displays page is contractually required to expose
/// (M5 contract §2.3's widget-id list, the `displays.*` row).
const DISPLAYS_IDS: &[&str] = &[
    "displays_canvas",
    "displays_enabled",
    "displays_resolution",
    "displays_refresh",
    "displays_scale",
    "displays_transform",
];

/// The rest-state gate: at rest, in `theme`, every probe point of the Displays
/// page paints something. No `KNOWN_BLANK` exemptions — the spec is explicit
/// that app widgets get none (§7).
fn displays_page_paints_at_rest(theme: &str) {
    let mut driver = SettingsDriver::open(theme, "displays");
    assert!(
        driver.wait_state("displays.dirty", "false", REACT),
        "the settings process never reported its model"
    );

    // Every contractual id must have reported an allocation…
    for id in DISPLAYS_IDS {
        let a = driver.alloc(id);
        assert!(
            a.w > 0 && a.h > 0,
            "{id} has a zero-area allocation {a:?} in the {theme} theme"
        );
    }

    // …and paint inside it.
    let background = driver.background();
    let frame = driver.capture();
    let mut blank = Vec::new();
    for id in DISPLAYS_IDS {
        let a = driver.alloc(id);
        if !support::paints_something(&frame, (a.x, a.y, a.w, a.h), background) {
            blank.push(*id);
        }
    }
    assert!(
        blank.is_empty(),
        "these Displays widgets paint nothing at rest in the {theme} theme: {blank:?}"
    );
}

#[test]
fn displays_page_paints_every_probe_point_at_rest_in_the_light_theme() {
    displays_page_paints_at_rest("light");
}

#[test]
fn displays_page_paints_every_probe_point_at_rest_in_the_dark_theme() {
    displays_page_paints_at_rest("dark");
}

#[test]
fn displays_page_paints_every_probe_point_at_rest_in_the_high_contrast_theme() {
    displays_page_paints_at_rest("hc");
}

/// The canvas specifically: its own backdrop is that of the area around it, which is not that of
/// the page. A point inside the canvas rect but away from every head tile is sampled: the margin
/// band `displays_canvas::compute_view` always leaves around the content, per
/// `state::CANVAS_MARGIN`.
// Mutation checks: paint the canvas in another colour; misspell the token of the area's.
#[test]
fn the_canvas_paints_its_own_backdrop() {
    let mut driver = SettingsDriver::open(TEST_THEME, "displays");
    assert!(driver.wait_state("displays.dirty", "false", REACT));
    // Just inside the canvas rect's top-left corner: within the margin band
    // every layout leaves around the content (`state::CANVAS_MARGIN`, 16
    // canvas px), so no head tile ever reaches it regardless of how many
    // heads the harness advertises.
    //
    // Where that is gets read again for every look: the page moves down as its
    // first frames settle, and the canvas is no longer where the first had it.
    let started = std::time::Instant::now();
    let mut expected;
    let inside = loop {
        let canvas = driver.alloc("displays_canvas");
        let inside = driver.pixel(canvas.x + 4, canvas.y + 4);
        let desk = driver.alloc("displays_desk");
        expected = driver.pixel(desk.x + 20, desk.y + desk.h / 2);
        if support::matches(inside, expected) || started.elapsed() >= REACT {
            break inside;
        }
        std::thread::sleep(support::POLL);
    };
    let page = driver.background();
    assert!(
        support::matches(inside, expected),
        "the canvas backdrop {inside:?} is not that of the area around it, {expected:?}"
    );
    assert!(
        !support::matches(inside, page),
        "the canvas backdrop {inside:?} is indistinguishable from the page {page:?}"
    );
}

/// The driver itself: the process boots on the page it was told to, and the
/// report carries both geometry and model state for it.
///
/// Mutation check: pass `"appearance"` as the page; the `displays_canvas`
/// probe point never appears and this fails. Restore.
#[test]
fn the_driver_opens_the_displays_page_and_reads_its_report() {
    let driver = SettingsDriver::open(TEST_THEME, "displays");
    assert!(
        driver
            .wait_state("displays.dirty", "false", REACT)
            .then_some(())
            .is_some(),
        "the report never carried a displays.dirty line"
    );
    let labels: Vec<String> = driver.probe_points().into_iter().map(|p| p.label).collect();
    assert!(
        labels.iter().any(|l| l == "displays_canvas"),
        "no displays_canvas probe point; got {labels:?}"
    );
}

/// The harness advertises `zwlr_output_manager_v1` and at least one head
/// (`settings/tests/outputs_client.rs` proves both), so the page must come up
/// live rather than in its unavailable state.
///
/// Mutation check: force `outputs_available = false` in
/// `SettingsModel::new`; the canvas disappears and this fails. Restore.
#[test]
fn the_displays_page_comes_up_live_under_the_harness() {
    let driver = SettingsDriver::open(TEST_THEME, "displays");
    let labels: Vec<String> = driver.probe_points().into_iter().map(|p| p.label).collect();
    assert!(
        !labels.iter().any(|l| l == "displays_unavailable"),
        "output management should be available under the harness; got {labels:?}"
    );
    assert!(labels.iter().any(|l| l == "displays_canvas"));
    let _ = Duration::from_secs(0); // keep the import honest if REACT is unused
}

/// Contract §2.8's P7-D54 regression: an embedded `DropDown` list must open
/// sized to its content rather than at a flat 240px, and over the page: beside
/// its button, with everything else where it was, and gone with a press on the page.
///
/// What the probe report actually exposes for an open drop-down (observed
/// live under this harness): the list body is retained in the settings
/// window's own tree — `DropDownC` opens no `xdg_popup` surface — so its
/// allocation is in the same window-local space as `root`, and the
/// `<id>_list` id sits on the popover's `contents` node, around the
/// `scrolledwindow` that has the list and the cap.
///
/// The harness head advertises a single resolution, so its one-row body is
/// 32px, far below the 240px cap. Two facts prove it opened content-sized
/// rather than flat: it is at least one row tall (not the old collapsed
/// ~16px), and it is *strictly* below the cap (not the flat 240 the bug
/// produced). It also fits inside the window.
///
/// The transform list is deliberately not asserted here: its eight variants
/// are as high as `DROP_DOWN_MAX_PX`, indistinguishable from the flat-240
/// bug — the short resolution list is the one that can tell content-sizing from
/// the cap.
///
/// Mutation check: have `DropDownC::build` set a `MinContentHeight` of the cap
/// as well; the strict-below-cap assertion fails. That a long list is no higher
/// than the cap is in `ui/tests/keyboard.rs`. And: leave the list in the page.
#[test]
fn a_drop_down_list_fits_inside_the_settings_window() {
    use icedtea_ui::widgets::drop_down::DROP_DOWN_MAX_PX;

    let mut driver = SettingsDriver::open(TEST_THEME, "displays");
    assert!(driver.wait_state("displays.dirty", "false", REACT));

    let root = driver.alloc("root");
    let resolution = driver.alloc("displays_resolution");
    let (x, y) = (
        resolution.x + resolution.w / 2,
        resolution.y + resolution.h / 2,
    );
    driver.click(x, y);

    // The retained list body reports its own allocation once it is revealed.
    // Poll past the collapsed intrinsic height: an unsized body reports ~16px,
    // so wait until it has actually been floored to at least one row.
    let one_row = 30;
    let cap = i32::try_from(DROP_DOWN_MAX_PX).unwrap();
    let list = {
        let mut found = None;
        let deadline = std::time::Instant::now() + REACT;
        while std::time::Instant::now() < deadline {
            if let Ok(a) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                driver.alloc("displays_resolution_list")
            })) && a.h >= one_row
            {
                found = Some(a);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        found.expect("the resolution list never reached its content height")
    };

    assert!(
        list.h <= cap,
        "the list is {}px tall, past the {DROP_DOWN_MAX_PX}px cap",
        list.h
    );
    assert!(
        list.y + list.h <= root.y + root.h,
        "the list runs past the bottom of the window: list {list:?}, root {root:?}"
    );
    // Content-sized, not flat: the single-resolution harness head yields a
    // one-row body, so the opened list is at least one row tall (ruling out
    // the old collapsed ~16px) *and* strictly below the 240px cap (ruling out
    // the flat-240 bug, whose 240px content clamps at or past the cap).
    assert!(
        list.h >= one_row,
        "the list collapsed to {}px, short of a single {one_row}px row — it \
         was never sized to its content",
        list.h
    );
    assert!(
        list.h < cap,
        "the list opened at the flat {DROP_DOWN_MAX_PX}px cap ({}px), not its \
         content height (a single {one_row}px resolution row)",
        list.h
    );
    let above = list.y + list.h == resolution.y;
    assert!(
        above || list.y == resolution.y + resolution.h,
        "{list:?} {resolution:?}"
    );
    assert_eq!(list.x, resolution.x);
    assert!(list.w >= resolution.w);
    let same = driver.alloc("displays_resolution");
    assert_eq!((same.x, same.y), (resolution.x, resolution.y));

    let canvas = driver.alloc("displays_canvas");
    driver.click(canvas.x + 3, canvas.y + 3);
    driver.wait_shown("displays_resolution_list", false);
}

/// Have the scale be what these `keys` write, with time for the model to answer each by its value.
fn type_scale(driver: &mut SettingsDriver, keys: &[(u32, &str)]) {
    const BACKSPACE: u32 = 14;
    const END: u32 = 107;
    let scale = driver.scrolled_to("displays_scale");
    driver.click(scale.x + 10, scale.y + scale.h / 2);
    driver.keyboard.key_press(END);
    for _ in 0.."1.00".len() {
        driver.keyboard.key_press(BACKSPACE);
    }
    for (key, value) in keys {
        driver.keyboard.key_press(*key);
        assert!(
            driver.wait_state("displays.scale", value, REACT),
            "{value} was not typed: {:?}",
            driver.state("displays.scale")
        );
    }
}

/// At 175 % the screen is lower than the window was. Apply is on it all the same, and gets one back.
// Mutation checks: do not have the window get smaller; ask for a least height of 700.
#[test]
fn apply_is_on_the_screen_after_the_scale_is_another() {
    use icedtea_harness::{Compositor, OutputChange, OutputManagerClient, TestClient};
    const BAR: i32 = 40;
    let compositor = Compositor::spawn();
    let socket = compositor.socket.clone();
    let output = OutputManagerClient::outputs(&socket).remove(0);
    let large = OutputChange::Resize(1680, 1050);
    OutputManagerClient::apply(&socket, &output.name, large);
    let bar = TestClient::map_layer_panel(&socket, BAR);
    let mut driver = SettingsDriver::open_in(compositor, TEST_THEME, "displays", None);
    assert!(driver.wait_state("displays.scale", "1", REACT));
    let window = |driver: &SettingsDriver| driver.compositor.snapshot().windows[0].geometry;
    let opened = window(&driver);
    assert!(opened.height > 600, "there is nothing to see: {opened:?}");

    // 1 . 7 5, and 1 .
    let first = [(2, "1"), (52, "1"), (8, "1.7"), (6, "1.75")];
    let back = [(2, "1")];
    for (keys, height) in [(&first[..], 1050), (&back[..], 600)] {
        type_scale(&mut driver, keys);
        driver.wait_shown("apply", true);
        let is = window(&driver);
        assert!(is.y >= BAR && is.y + is.height <= height, "{is:?}");
        let apply = driver.at_rest("apply");
        assert!(apply.y + apply.h <= is.y + is.height, "{apply:?}, {is:?}");
        driver.click(apply.x + apply.w / 2, apply.y + apply.h / 2);
        assert!(driver.wait_state("displays.dirty", "false", REACT));
        assert!(driver.wait_state("displays.in_flight", "false", REACT));
        driver.wait_shown("footer", false);
        driver.find_window();
    }
    let now = OutputManagerClient::outputs(&socket).remove(0);
    assert_eq!(now.scale, 1.0);
    // Before the compositor, which it is a client of.
    drop(bar);
}

/// A scale is typed one key at a time, and the model repeats each value it gets;
/// one that it changes itself is shown.
///
/// Mutation check: have `SpinButtonC` write out every value it is given.
#[test]
fn a_scale_can_be_typed_and_reverted() {
    let mut driver = SettingsDriver::open(TEST_THEME, "displays");
    assert!(driver.wait_state("displays.scale", "1", REACT));
    // The text alone: a stepper shows where the pointer is. The page is not
    // always at the same height.
    let text = |driver: &mut SettingsDriver| -> Vec<_> {
        let scale = driver.alloc("displays_scale");
        let frame = driver.capture();
        (scale.y + 2..scale.y + scale.h - 2)
            .flat_map(|y| (scale.x + 4..scale.x + scale.w / 2).map(move |x| (x as u32, y as u32)))
            .map(|(x, y)| support::pixel_at(&frame, x, y))
            .collect()
    };
    // The report of a layout comes before its first frame, so this may still show the
    // page without its outputs: it is there once it stays the same.
    let mut before = text(&mut driver);
    let mut same = 0;
    let deadline = std::time::Instant::now() + REACT;
    while same < 10 {
        assert!(
            std::time::Instant::now() < deadline,
            "the page does not settle"
        );
        std::thread::sleep(Duration::from_millis(25));
        let now = text(&mut driver);
        same = if now == before { same + 1 } else { 0 };
        before = now;
    }
    // 1 . 2 5
    type_scale(&mut driver, &[(2, "1"), (52, "1"), (3, "1.2"), (6, "1.25")]);
    // The model answers before the window shows it.
    let deadline = std::time::Instant::now() + REACT;
    while text(&mut driver) == before {
        assert!(
            std::time::Instant::now() < deadline,
            "what was typed never showed"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let revert = {
        driver.wait_shown("revert", true);
        driver.alloc("revert")
    };
    driver.click(revert.x + revert.w / 2, revert.y + revert.h / 2);
    assert!(driver.wait_state("displays.scale", "1", REACT));
    let deadline = std::time::Instant::now() + REACT;
    while text(&mut driver) != before {
        assert!(
            std::time::Instant::now() < deadline,
            "the scale still shows what was typed"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}
