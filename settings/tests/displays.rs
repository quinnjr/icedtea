//! The Displays page's gates: rest-state paint, drag-to-snap, drop-down fit.

#[path = "support/displays.rs"]
mod support;

use std::time::Duration;

use icedtea_settings::pages::displays::canvas::CANVAS_BG;
use support::{REACT, SettingsDriver, TEST_THEME};

/// [`CANVAS_BG`] as the `u8` triple a screencopy pixel compares against —
/// `settings/tests/appearance.rs`'s own `Rgba` → `(u8, u8, u8)` conversion,
/// verbatim.
fn canvas_bg_rgb() -> (u8, u8, u8) {
    (
        (CANVAS_BG.r * 255.0).round() as u8,
        (CANVAS_BG.g * 255.0).round() as u8,
        (CANVAS_BG.b * 255.0).round() as u8,
    )
}

/// Every id the Displays page is contractually required to expose
/// (M5 contract §2.3's widget-id list, the `displays.*` row).
const DISPLAYS_IDS: &[&str] = &[
    "displays_canvas",
    "displays_enabled",
    "displays_resolution",
    "displays_refresh",
    "displays_scale",
    "displays_transform",
    "displays_position",
    "displays_status",
    "displays_test",
    "displays_revert",
    "displays_apply",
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

/// The canvas specifically: its own backdrop must be [`CANVAS_BG`], not
/// merely "some colour that differs from the window background" — a
/// transparent/gutted `draw()` lets the harness wallpaper bleed through the
/// drawing area, which *also* differs from the plain page background and
/// would pass a differs-from-page check by accident. Sampling a point inside
/// the canvas rect but away from every head tile (the margin band
/// `displays_canvas::compute_view` always leaves around the content, per
/// `state::CANVAS_MARGIN`) and asserting it is [`CANVAS_BG`] catches that: the
/// real `draw()` fills the whole rect with `CANVAS_BG` as its first
/// statement, but a canvas that painted nothing shows wallpaper, not
/// `CANVAS_BG`, at that point.
///
/// Mutation check: make `CANVAS_BG` equal the theme's window background; this
/// fails (the assertion below no longer distinguishes canvas from page).
/// Mutation check 2 (the whole gate, not just this assertion): gut
/// `canvas::draw`'s body so it issues no `draw_rect` calls at all; the sampled
/// point then reads harness wallpaper instead of `CANVAS_BG` and this fails.
/// Restore both.
#[test]
fn the_canvas_paints_its_own_backdrop() {
    let mut driver = SettingsDriver::open(TEST_THEME, "displays");
    assert!(driver.wait_state("displays.dirty", "false", REACT));
    let expected = canvas_bg_rgb();
    // Just inside the canvas rect's top-left corner: within the margin band
    // every layout leaves around the content (`state::CANVAS_MARGIN`, 16
    // canvas px), so no head tile ever reaches it regardless of how many
    // heads the harness advertises.
    //
    // Where that is gets read again for every look: the page moves down as its
    // first frames settle, and the canvas is no longer where the first had it.
    let started = std::time::Instant::now();
    let inside = loop {
        let canvas = driver.alloc("displays_canvas");
        let inside = driver.pixel(canvas.x + 4, canvas.y + 4);
        if support::matches(inside, expected) || started.elapsed() >= REACT {
            break inside;
        }
        std::thread::sleep(support::POLL);
    };
    let footer = driver.alloc("displays_footer");
    let page = driver.pixel(footer.x + 2, footer.y + footer.h / 2);
    assert!(
        support::matches(inside, expected),
        "the canvas backdrop {inside:?} does not match CANVAS_BG {expected:?} \
         (a blank/transparent draw() would show the harness wallpaper here instead)"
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
    assert!(labels.iter().any(|l| l == "displays_apply"));
    let _ = Duration::from_secs(0); // keep the import honest if REACT is unused
}

/// Contract §2.8's P7-D54 regression: an embedded `DropDown` list must open
/// sized to its content rather than at a flat 240px.
///
/// What the probe report actually exposes for an open drop-down (observed
/// live under this harness): the list body is retained in the settings
/// window's own tree — `DropDownC` opens no `xdg_popup` surface — so its
/// allocation is in the same window-local space as `root`, and the
/// `<id>_list` id sits on the popover's `contents` node, around the
/// `scrolledwindow` that has the list and the cap.
///
/// The harness head advertises a single resolution, so its one-row body is
/// about 50px: a row of text with 8px of padding, and 8px of margin around
/// the list, far below the 240px cap. Two facts prove it opened content-sized
/// rather than flat: it is at least one row tall (not the old collapsed
/// ~16px), and it is *strictly* below the cap (not the flat 240 the bug
/// produced). It also fits inside the window.
///
/// The transform list is deliberately not asserted here: its eight variants
/// clamp to exactly `DROP_DOWN_MAX_PX`, indistinguishable from the flat-240
/// bug and, anchored low on the page, genuinely taller than the window — the
/// short resolution list is the one that can tell content-sizing from the cap.
///
/// Mutation check: have `DropDownC::build` set a `MinContentHeight` of the cap
/// as well; the strict-below-cap assertion fails. That a long list is no higher
/// than the cap is in `ui/tests/keyboard.rs`.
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
    // A line of text, and the 8px of padding above and below it.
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
}

/// A scale is typed one key at a time, and the model repeats each value it gets;
/// one that it changes itself is shown.
///
/// Mutation check: have `SpinButtonC` write out every value it is given.
#[test]
fn a_scale_can_be_typed_and_reverted() {
    const BACKSPACE: u32 = 14;
    const END: u32 = 107;
    let mut driver = SettingsDriver::open(TEST_THEME, "displays");
    assert!(driver.wait_state("displays.scale", "1", REACT));
    let scale = driver.alloc("displays_scale");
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
    driver.click(scale.x + 10, scale.y + scale.h / 2);
    driver.keyboard.key_press(END);
    for _ in 0.."1.00".len() {
        driver.keyboard.key_press(BACKSPACE);
    }
    // 1 . 2 5, with time for the model to answer each.
    for (key, value) in [(2, "1"), (52, "1"), (3, "1.2"), (6, "1.25")] {
        driver.keyboard.key_press(key);
        assert!(
            driver.wait_state("displays.scale", value, REACT),
            "{value} was not typed: {:?}",
            driver.state("displays.scale")
        );
    }
    // The model answers before the window shows it.
    let deadline = std::time::Instant::now() + REACT;
    while text(&mut driver) == before {
        assert!(
            std::time::Instant::now() < deadline,
            "what was typed never showed"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let revert = driver.alloc("displays_revert");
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
