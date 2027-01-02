//! `ScrolledWindow` as a working viewport, driven through `App::run_offscreen`
//! -- real layout, hit testing, dispatch, ticks and paint.
//!
//! The scroller's content is a column of buttons, each reporting its own
//! index when clicked, so "what is under this point" is answered by the same
//! path a user's click takes.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use icedtea_ui::anim::ManualClock;
use icedtea_ui::css::cascade::CompiledSheet;
use icedtea_ui::icons::IconTheme;
use icedtea_ui::layout::Align;
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::app::{Frames, ScriptStep};
use icedtea_ui::view::builders::{
    ScrolledWindowExt, StackExt, box_, button, label, list_box, list_box_row, scrolled_window,
    stack, stack_page,
};
use icedtea_ui::view::{App, Cmd, View};
use icedtea_ui::widgets::{Orientation, Policy};
use icedtea_ui::window::InputEvent;
use icedtea_ui::window::keyboard::{KeyEvent, Mods};
use icedtea_ui::window::pointer::{BTN_LEFT, Scroll, ScrollSource};
use xkbcommon::xkb::keysyms;

const SIZE: (u32, u32) = (200, 200);
const ROWS: usize = 20;
/// Row height set by the sheet below, so the arithmetic is the test's own.
const ROW: f64 = 30.0;
/// The header above the scroller; the footer below it is the same height.
const HEADER: f64 = 20.0;

const CSS: &str = "
    window { background-color: #000000; }
    label { min-height: 0; }
    #head, #foot { min-height: 20px; background-color: #0000ff; }
    button { min-height: 30px; padding: 0; margin: 0; border: none;
             background-color: #00ff00; }
    scrollbar { background-color: #ff0000; }
    scrollbar slider { min-width: 10px; min-height: 10px;
                       background-color: #ffffff; }
";

#[derive(Debug, Clone, PartialEq)]
enum Msg {
    Clicked(usize),
    Scrolled(f64),
    Reveal(&'static str),
    /// So many rows came above the others.
    Above(usize),
    /// The keyboard goes there.
    Focus(&'static str),
}

type Seen = Rc<RefCell<Vec<Msg>>>;

struct Model {
    seen: Seen,
    reveal: &'static str,
    above: usize,
    shape: fn(&Model) -> View<Msg>,
}

fn update(m: &mut Model, msg: Msg) -> Cmd<Msg> {
    if let Msg::Reveal(id) = &msg {
        m.reveal = id;
    }
    if let Msg::Above(rows) = &msg {
        m.above = *rows;
    }
    let cmd = match &msg {
        Msg::Focus(id) => Cmd::FocusId((*id).to_owned()),
        _ => Cmd::None,
    };
    m.seen.borrow_mut().push(msg);
    cmd
}

fn rows(count: usize) -> View<Msg> {
    box_(
        Orientation::Vertical,
        (0..count).map(|i| {
            button("")
                .id(&format!("row{i}"))
                .key(i)
                .halign(Align::Fill)
                .on_click(Msg::Clicked(i))
        }),
    )
    .id("rows")
}

fn framed(scroller: View<Msg>) -> View<Msg> {
    let fill = Align::Fill;
    box_(
        Orientation::Vertical,
        [
            label("").id("head").halign(fill),
            scroller.id("scroller").vexpand(true).halign(fill),
            label("").id("foot").halign(fill),
        ],
    )
    .id("page")
    .vexpand(true)
    .halign(fill)
}

fn long(m: &Model) -> View<Msg> {
    framed(
        scrolled_window(rows(ROWS))
            .scroll_to(m.reveal)
            .on_scrolled(Msg::Scrolled),
    )
}

/// Run `steps` and return the frames, the messages and the last probe report.
fn run(shape: fn(&Model) -> View<Msg>, steps: Vec<ScriptStep<Msg>>) -> (Frames, Vec<Msg>, String) {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let report: PathBuf = std::env::temp_dir().join(format!(
        "icedtea-scroll-{}-{}.txt",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let seen = Seen::default();
    let model = Model {
        seen: Rc::clone(&seen),
        reveal: "",
        above: 0,
        shape,
    };
    let frames = App::new(model, update, |m: &Model| (m.shape)(m))
        .with_sheet(CompiledSheet::compile(CSS))
        .with_probe_report(report.clone())
        .run_offscreen(SIZE, Rc::new(ManualClock::new()), steps)
        .expect("the offscreen loop runs");
    let text = std::fs::read_to_string(&report).unwrap_or_default();
    let _ = std::fs::remove_file(&report);
    let seen = seen.borrow().clone();
    (frames, seen, text)
}

/// `id`'s last reported allocation, `(x, y, w, h)`.
fn alloc(report: &str, id: &str) -> (f64, f64, f64, f64) {
    let prefix = format!("alloc {id} ");
    let line = report
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix(&prefix))
        .unwrap_or_else(|| panic!("#{id} was never laid out:\n{report}"));
    let n: Vec<f64> = line
        .split_whitespace()
        .filter_map(|v| v.parse().ok())
        .collect();
    (n[0], n[1], n[2], n[3])
}

fn at(x: f64, y: f64) -> ScriptStep<Msg> {
    ScriptStep::Event(InputEvent::PointerMotion { x, y, time_ms: 0 })
}

fn press(pressed: bool) -> ScriptStep<Msg> {
    ScriptStep::Event(InputEvent::PointerButton {
        button: BTN_LEFT,
        pressed,
        serial: 1,
        time_ms: 0,
    })
}

fn wheel(dy: f32) -> ScriptStep<Msg> {
    ScriptStep::Event(InputEvent::Scroll(Scroll {
        dx: 0.0,
        dy,
        source: ScrollSource::Wheel,
        stop: false,
        time_ms: 0,
    }))
}

/// Enough frames for a controller to read its layout and settle.
fn settle() -> Vec<ScriptStep<Msg>> {
    (0..4)
        .flat_map(|_| {
            [
                ScriptStep::Advance(Duration::from_millis(16)),
                ScriptStep::Capture,
            ]
        })
        .collect()
}

fn steps(parts: Vec<Vec<ScriptStep<Msg>>>) -> Vec<ScriptStep<Msg>> {
    parts.into_iter().flatten().collect()
}

#[test]
fn a_long_list_takes_the_space_it_is_given_not_the_space_it_wants() {
    // Mutation check: drop the frame's `position: absolute` / zero flex basis
    // and the 600px list pushes #foot off the 200px surface.
    let (_, _, report) = run(long, settle());
    let page = f64::from(SIZE.1);
    assert_eq!(
        alloc(&report, "scroller"),
        (0.0, HEADER, 200.0, page - 2.0 * HEADER)
    );
    assert_eq!(alloc(&report, "foot").1, page - HEADER);
    let (_, _, width, height) = alloc(&report, "rows");
    assert_eq!((width, height), (200.0, ROW * ROWS as f64));
}

#[test]
fn the_wheel_moves_the_content_and_clicks_land_on_what_is_shown() {
    // Mutation check: drop the offset from `LayoutTree::absolute_origin` and
    // the click reports row 1, not row 4.
    let (_, seen, report) = run(
        long,
        steps(vec![
            settle(),
            vec![at(50.0, HEADER + 45.0), wheel(90.0)],
            settle(),
            vec![press(true), press(false)],
            settle(),
        ]),
    );
    assert_eq!(alloc(&report, "row0").1, HEADER - 90.0);
    assert!(seen.contains(&Msg::Scrolled(90.0)), "{seen:?}");
    assert!(seen.contains(&Msg::Clicked(4)), "{seen:?}");
}

#[test]
fn the_last_row_is_reachable_and_scrolling_stops_there() {
    let (_, seen, report) = run(
        long,
        steps(vec![
            settle(),
            vec![at(50.0, 170.0), wheel(10_000.0)],
            settle(),
            vec![press(true), press(false)],
            settle(),
        ]),
    );
    let (_, y, _, h) = alloc(&report, &format!("row{}", ROWS - 1));
    assert_eq!(y + h, f64::from(SIZE.1) - HEADER);
    assert!(seen.contains(&Msg::Clicked(ROWS - 1)), "{seen:?}");
}

#[test]
fn scrolled_content_never_paints_outside_the_viewport() {
    // Mutation check: remove the `clip_rect` in `view::render::paint_one` and
    // the green rows cover the blue header.
    let (frames, _, _) = run(
        long,
        steps(vec![settle(), vec![at(50.0, 100.0), wheel(45.0)], settle()]),
    );
    let last = frames.len() - 1;
    let px = |x, y| frames.pixel(last, x, y).expect("inside the frame");
    let blue = px(100, 0);
    for y in (0..HEADER as u32).chain(SIZE.1 - HEADER as u32..SIZE.1) {
        assert_eq!(px(100, y), blue, "the content painted over row {y}");
    }
    assert_ne!(px(100, 100), blue, "and the list itself is drawn");
}

#[test]
fn dragging_the_bar_scrolls_to_the_end() {
    let x = f64::from(SIZE.0) - 4.0;
    let (frames, seen, report) = run(
        long,
        steps(vec![
            settle(),
            vec![at(x, HEADER + 5.0), press(true), at(x, 199.0)],
            settle(),
            vec![press(false)],
            settle(),
        ]),
    );
    let (_, y, _, h) = alloc(&report, &format!("row{}", ROWS - 1));
    assert_eq!(y + h, f64::from(SIZE.1) - HEADER, "dragged to the end");
    assert!(
        !seen.iter().any(|m| matches!(m, Msg::Clicked(_))),
        "a press on the bar is not a click on the row under it: {seen:?}"
    );
    // The slider is drawn where the drag left it: white at the bottom of the
    // trough, not at the top.
    let last = frames.len() - 1;
    let px = |y| frames.pixel(last, x as u32, y).expect("inside the frame");
    let bottom = SIZE.1 - HEADER as u32 - 6;
    assert_eq!((px(bottom).0, px(bottom).1, px(bottom).2), (255, 255, 255));
    assert_ne!(px(HEADER as u32 + 6), px(bottom));
}

#[test]
fn scroll_to_brings_a_row_into_view_once() {
    let (_, _, report) = run(
        long,
        steps(vec![
            settle(),
            vec![ScriptStep::Message(Msg::Reveal("row15"))],
            settle(),
        ]),
    );
    let (_, y, _, h) = alloc(&report, "row15");
    assert!(
        y >= HEADER && y + h <= f64::from(SIZE.1) - HEADER,
        "row15 at {y}"
    );
    // The same id on later frames must not pin the list there.
    let (_, _, report) = run(
        long,
        steps(vec![
            settle(),
            vec![ScriptStep::Message(Msg::Reveal("row15"))],
            settle(),
            vec![at(50.0, 100.0), wheel(-10_000.0)],
            settle(),
        ]),
    );
    assert_eq!(alloc(&report, "row0").1, HEADER);
}

#[test]
fn a_list_that_fits_neither_scrolls_nor_shows_a_bar() {
    fn short(_: &Model) -> View<Msg> {
        framed(scrolled_window(rows(2)).on_scrolled(Msg::Scrolled))
    }
    let (frames, seen, report) = run(
        short,
        steps(vec![settle(), vec![at(50.0, 40.0), wheel(50.0)], settle()]),
    );
    assert_eq!(alloc(&report, "row0").1, HEADER, "packed at the top");
    assert!(seen.is_empty(), "{seen:?}");
    let last = frames.len() - 1;
    let px = |x| frames.pixel(last, x, 30).expect("inside the frame");
    assert_eq!(px(196), px(100), "no bar over the row");
}

#[test]
fn a_never_policy_asks_for_the_contents_width() {
    // GTK: an axis that cannot scroll must be as big as its child.
    fn narrow(_: &Model) -> View<Msg> {
        box_(
            Orientation::Horizontal,
            [
                scrolled_window(rows(ROWS).width_request(70))
                    .hscrollbar_policy(Policy::Never)
                    .id("never")
                    .vexpand(true),
                scrolled_window(rows(ROWS).width_request(70))
                    .id("automatic")
                    .vexpand(true),
            ],
        )
        .vexpand(true)
    }
    let (_, _, report) = run(narrow, settle());
    assert_eq!(alloc(&report, "never").2, 70.0);
    assert_eq!(alloc(&report, "automatic").2, 0.0);
}

#[test]
fn the_innermost_scroller_takes_the_wheel() {
    fn nested(_: &Model) -> View<Msg> {
        framed(scrolled_window(box_(
            Orientation::Vertical,
            [
                scrolled_window(rows(ROWS))
                    .min_content_height(90)
                    .id("inner")
                    .halign(Align::Fill),
                label("").id("tall").height_request(400),
            ],
        )))
    }
    let (_, _, report) = run(
        nested,
        steps(vec![
            settle(),
            vec![at(50.0, HEADER + 30.0), wheel(60.0)],
            settle(),
        ]),
    );
    assert_eq!(alloc(&report, "inner").1, HEADER, "the outer one stayed");
    assert_eq!(alloc(&report, "row0").1, HEADER - 60.0);
}

/// A stack page holding a scroller fills the stack.
///
/// Repeated because the layout side table is unordered: the page used to be
/// placed as a flex child whenever its record was applied before the stack's
/// own grid container, which left it zero pixels wide in some runs.
#[test]
fn a_scroller_fills_its_stack_page_whatever_order_layout_is_applied_in() {
    let view = |_: &()| -> View<()> {
        stack([
            stack_page("other", "Other", label("other")),
            stack_page(
                "list",
                "List",
                scrolled_window(label("body"))
                    .id("list")
                    .halign(Align::Fill)
                    .vexpand(true),
            ),
        ])
        .visible_child("list")
        .halign(Align::Fill)
        .vexpand(true)
    };
    for round in 0..32 {
        let probe = App::new((), |_: &mut (), (): ()| Cmd::None, view)
            .probe(
                SIZE,
                CompiledSheet::compile(CSS),
                FontDatabase::new(),
                IconTheme::with_name_and_roots("hicolor", vec![]),
                Rc::new(ManualClock::new()),
            )
            .expect("the stack lays out offscreen");
        let list = probe
            .root()
            .descendants()
            .find(|n| n.id().is_some_and(|id| id.as_str() == "list"))
            .expect("#list");
        let rect = probe
            .allocation(&list)
            .expect("#list is laid out")
            .border_box;
        assert_eq!((rect.width, rect.height), (200.0, 200.0), "round {round}");
    }
}

/// The row under a still pointer goes away (a search narrowed the list); the
/// wheel still scrolls what is there now.
#[test]
fn the_wheel_works_after_the_hovered_row_is_removed() {
    let shape = |m: &Model| {
        let first = if m.reveal == "narrowed" { 100 } else { 0 };
        framed(
            scrolled_window(box_(
                Orientation::Vertical,
                (first..first + ROWS).map(|i| button("").key(i).halign(Align::Fill)),
            ))
            .on_scrolled(Msg::Scrolled),
        )
    };
    let (_, seen, _) = run(
        shape,
        steps(vec![
            settle(),
            vec![
                ScriptStep::Event(InputEvent::pointer_enter(100.0, 100.0, 1)),
                ScriptStep::Message(Msg::Reveal("narrowed")),
                wheel(30.0),
            ],
            settle(),
        ]),
    );
    assert!(seen.contains(&Msg::Scrolled(30.0)), "{seen:?}");
}

/// Scrolling a page past a spin button moves the page, not the value.
#[test]
fn the_wheel_passes_an_unfocused_spin_button_by() {
    let shape = |_: &Model| {
        let spin = icedtea_ui::widgets::spin_button::spin_button(5.0, 0.0, 10.0)
            .halign(Align::Fill)
            .height_request(100)
            .on_value_changed(|_| Msg::Clicked(999));
        framed(
            scrolled_window(box_(Orientation::Vertical, [spin, rows(ROWS)]))
                .on_scrolled(Msg::Scrolled),
        )
    };
    let (_, seen, _) = run(
        shape,
        steps(vec![
            settle(),
            vec![
                ScriptStep::Event(InputEvent::pointer_enter(60.0, 60.0, 1)),
                wheel(30.0),
            ],
            settle(),
        ]),
    );
    assert!(seen.contains(&Msg::Scrolled(30.0)), "{seen:?}");
    assert!(!seen.contains(&Msg::Clicked(999)), "{seen:?}");
}

/// One that has the focus steps once for each notch, or for as far on a touchpad, and
/// keeps the rest from the page around it.
// Mutation check: step at every event, step once however far, forget the rest of a
// step, or keep it over a turn, the end of a gesture or another visit.
#[test]
fn a_focused_spin_button_steps_once_for_each_notch() {
    let shape = |_: &Model| {
        let spin = icedtea_ui::widgets::spin_button::spin_button(50.0, 0.0, 100.0)
            .halign(Align::Fill)
            .height_request(100)
            .on_value_changed(|value| Msg::Clicked(value as usize));
        framed(
            scrolled_window(box_(Orientation::Vertical, [spin, rows(ROWS)]))
                .on_scrolled(Msg::Scrolled),
        )
    };
    let end = || {
        ScriptStep::Event(InputEvent::Scroll(Scroll {
            dx: 0.0,
            dy: 0.0,
            source: ScrollSource::Finger,
            stop: true,
            time_ms: 0,
        }))
    };
    let enter = || ScriptStep::Event(InputEvent::pointer_enter(20.0, 60.0, 1));
    let parts = |count: usize| (0..count).map(|_| wheel(60.0 / count as f32)).collect();
    type Case = (&'static str, Vec<ScriptStep<Msg>>, &'static [usize]);
    let cases: Vec<Case> = vec![
        ("a notch", vec![wheel(60.0)], &[49]),
        ("up", vec![wheel(-60.0)], &[51]),
        ("three at once", vec![wheel(180.0)], &[47]),
        ("in quarters", parts(4), &[49]),
        ("in sevenths", parts(7), &[49]),
        ("in hundredths", parts(100), &[49]),
        ("not quite", vec![wheel(58.0)], &[]),
        ("one and a half", vec![wheel(90.0), wheel(30.0)], &[49, 48]),
        (
            "turned back",
            vec![wheel(45.0), wheel(-45.0), wheel(-15.0)],
            &[51],
        ),
        ("two gestures", vec![wheel(58.0), end(), wheel(58.0)], &[]),
        (
            "two visits",
            vec![
                wheel(58.0),
                ScriptStep::Event(InputEvent::PointerLeave),
                enter(),
                wheel(58.0),
            ],
            &[],
        ),
    ];
    for (what, scrolls, expected) in cases {
        let focus = vec![enter(), press(true), press(false)];
        let (_, seen, _) = run(shape, steps(vec![settle(), focus, scrolls, settle()]));
        let expected: Vec<Msg> = expected.iter().map(|v| Msg::Clicked(*v)).collect();
        assert_eq!(seen, expected, "{what}");
    }
}

/// What was turned of a notch counts no more once the page was scrolled in between, with
/// the pointer still on the button, nor if only the focus was elsewhere.
// Mutation check: keep it over either.
#[test]
fn a_notch_begun_in_a_spin_button_is_over_without_the_focus() {
    let shape = |_: &Model| {
        let spin = icedtea_ui::widgets::spin_button::spin_button(50.0, 0.0, 100.0)
            .halign(Align::Fill)
            .height_request(100)
            .on_value_changed(|value| Msg::Clicked(value as usize));
        framed(
            scrolled_window(box_(Orientation::Vertical, [spin, rows(ROWS)]))
                .on_scrolled(Msg::Scrolled),
        )
    };
    let tab = |mods| {
        ScriptStep::Event(InputEvent::Key(KeyEvent {
            keycode: 0,
            keysym: keysyms::KEY_Tab.into(),
            base: keysyms::KEY_Tab.into(),
            utf8: None,
            mods,
            consumed: Mods::empty(),
            pressed: true,
            repeat: false,
            serial: 0,
            time_ms: 0,
        }))
    };
    let steps = |elsewhere: Vec<_>| {
        steps(vec![
            settle(),
            vec![
                ScriptStep::Event(InputEvent::pointer_enter(20.0, 60.0, 1)),
                press(true),
                press(false),
                wheel(30.0),
                tab(Mods::empty()),
            ],
            elsewhere,
            vec![tab(Mods::SHIFT), wheel(40.0)],
            settle(),
            vec![wheel(80.0)],
            settle(),
        ])
    };
    let (_, seen, _) = run(shape, steps(vec![wheel(1.0)]));
    // The page moved, so the button had no focus then. It has it again, which moves the
    // page back, and takes 120 px in two parts for two steps, not 150.
    let expected = [Msg::Scrolled(1.0), Msg::Scrolled(0.0), Msg::Clicked(48)];
    assert_eq!(seen, expected);
    let (_, seen, _) = run(shape, steps(vec![]));
    assert_eq!(seen, [Msg::Clicked(48)]);
}

/// New content in a scroller starts at its top, not where the old one was.
#[test]
fn different_content_starts_at_the_top() {
    let shape = |m: &Model| {
        framed(
            scrolled_window(rows(ROWS))
                .scroll_reset(m.reveal)
                .on_scrolled(Msg::Scrolled),
        )
    };
    let (_, _, report) = run(
        shape,
        steps(vec![
            settle(),
            vec![
                ScriptStep::Event(InputEvent::pointer_enter(100.0, 100.0, 1)),
                wheel(90.0),
            ],
            settle(),
            vec![ScriptStep::Message(Msg::Reveal("other"))],
            settle(),
        ]),
    );
    assert_eq!(alloc(&report, "row0").1, HEADER);
}

/// Asking for the same row again finds it again, scrolled away from or not.
#[test]
fn a_repeated_request_scrolls_back_to_the_same_child() {
    let shape = |m: &Model| {
        let seen = m.seen.borrow();
        let asked = seen.iter().filter(|msg| matches!(msg, Msg::Reveal(_)));
        framed(
            scrolled_window(rows(ROWS))
                .scroll_to(m.reveal)
                .scroll_request(asked.count() as i64)
                .on_scrolled(Msg::Scrolled),
        )
    };
    let ask = || vec![ScriptStep::Message(Msg::Reveal("row15"))];
    let after = |parts| alloc(&run(shape, steps(parts)).2, "row15").1;
    let shown = after(vec![settle(), ask(), settle()]);
    let away = || vec![at(50.0, 100.0), wheel(-10_000.0)];
    assert!(after(vec![settle(), ask(), settle(), away(), settle()]) > f64::from(SIZE.1));
    assert_eq!(
        after(vec![
            settle(),
            ask(),
            settle(),
            away(),
            settle(),
            ask(),
            settle()
        ]),
        shown
    );
}

/// A strip of tabs wider than the window, in a page taller than it: the wheel
/// moves the strip sideways where the pointer is on it, and the page elsewhere.
#[test]
fn a_plain_wheel_scrolls_a_sideways_scroller() {
    let shape = |_: &Model| {
        let tabs = box_(
            Orientation::Horizontal,
            (0..6).map(|i| button("").id(&format!("tab{i}")).width_request(100)),
        );
        let strip = scrolled_window(tabs)
            .vscrollbar_policy(Policy::Never)
            .halign(Align::Fill);
        framed(scrolled_window(box_(
            Orientation::Vertical,
            [strip, rows(ROWS)],
        )))
    };
    let start = run(shape, settle()).2;
    let after = |y| {
        run(
            shape,
            steps(vec![settle(), vec![at(50.0, y), wheel(40.0)], settle()]),
        )
        .2
    };
    let (tab, row) = (alloc(&start, "tab0"), alloc(&start, "row0"));
    let over_strip = after(tab.1 + tab.3 / 2.0);
    assert_eq!(alloc(&over_strip, "tab0").0, tab.0 - 40.0);
    assert_eq!(alloc(&over_strip, "row0").1, row.1);
    let over_rows = after(row.1 + row.3 / 2.0);
    assert_eq!(alloc(&over_rows, "tab0").0, tab.0);
    assert_eq!(alloc(&over_rows, "row0").1, row.1 - 40.0);
}

/// A tab left scrolled is still scrolled when it is shown again.
#[test]
fn a_hidden_page_keeps_its_scroll_position() {
    let shape = |m: &Model| {
        let shown = if m.reveal.is_empty() {
            "list"
        } else {
            m.reveal
        };
        framed(
            stack([
                stack_page(
                    "list",
                    "List",
                    scrolled_window(rows(ROWS))
                        .halign(Align::Fill)
                        .vexpand(true),
                ),
                stack_page("other", "Other", label("other")),
            ])
            .visible_child(shown),
        )
    };
    let start = run(shape, settle()).2;
    let end = run(
        shape,
        steps(vec![
            settle(),
            vec![at(50.0, 100.0), wheel(90.0)],
            settle(),
            vec![ScriptStep::Message(Msg::Reveal("other"))],
            settle(),
            vec![ScriptStep::Message(Msg::Reveal("list"))],
            settle(),
        ]),
    )
    .2;
    assert_eq!(alloc(&end, "row0").1, alloc(&start, "row0").1 - 90.0);
}

/// The view stays with what is in it when rows come and go above, in the very frame they do.
// Mutation checks: do not move; move by the sum and not by what came since.
#[test]
fn rows_that_come_above_do_not_move_what_is_in_view() {
    fn growing(m: &Model) -> View<Msg> {
        let new = (0..m.above).map(|at| button("").id(&format!("new{at}")).halign(Align::Fill));
        let rows = new.chain([rows(ROWS)]);
        let px = i64::try_from(m.above).expect("few") * ROW as i64;
        let content = box_(Orientation::Vertical, rows);
        framed(scrolled_window(content).scroll_shift(px))
    }
    let at_first = || steps(vec![settle(), vec![at(50.0, 100.0), wheel(95.0)], settle()]);
    let (_, _, before) = run(growing, at_first());
    let place = alloc(&before, "row5");
    for rows in [vec![2], vec![3, 1]] {
        let change = rows
            .iter()
            .map(|rows| ScriptStep::CaptureOf(Msg::Above(*rows)));
        let (_, _, after) = run(growing, steps(vec![at_first(), change.collect()]));
        assert_eq!(alloc(&after, "row5"), place, "{rows:?}");
        let end = vec![
            at_first(),
            vec![ScriptStep::Message(Msg::Above(rows[0]))],
            settle(),
        ];
        assert_eq!(
            alloc(&run(growing, steps(end)).2, "row5"),
            place,
            "{rows:?}"
        );
    }
}

/// A list is longer than its page: that it gets the keyboard is no reason to show its beginning to
/// who has scrolled on. One that is out of view, or nearly, comes into it.
// Mutation checks: show the beginning in any case; never.
#[test]
fn a_list_that_gets_the_keyboard_stays_where_it_is() {
    fn list(m: &Model) -> View<Msg> {
        let rows = (0..ROWS).map(|at| list_box_row(label("").height_request(30)).key(at));
        let px = i32::try_from(m.above).expect("few");
        let above = (px > 0).then(|| label("").id("above").height_request(px));
        let list = list_box(rows).id("rows").halign(Align::Fill);
        let content = box_(Orientation::Vertical, above.into_iter().chain([list]));
        framed(scrolled_window(content).on_scrolled(Msg::Scrolled))
    }
    let places = |above: usize, by: f32| {
        let before = || {
            let start = vec![ScriptStep::Message(Msg::Above(above))];
            let turn = vec![at(50.0, 100.0), wheel(by)];
            steps(vec![start, settle(), turn, settle()])
        };
        let focus = vec![ScriptStep::Message(Msg::Focus("rows"))];
        let after = steps(vec![before(), focus, settle()]);
        [before(), after].map(|steps| alloc(&run(list, steps).2, "rows").1)
    };
    for by in [1.0, 300.0, 10_000.0] {
        let [before, after] = places(0, by);
        assert!(before < HEADER);
        assert_eq!(before, after, "{by}");
    }
    for (above, by) in [(1000, 0.0), (1000, 900.0), (100, 0.0)] {
        let [before, after] = places(above, by);
        assert!(before > HEADER + 50.0, "{above}: {before}");
        assert!((HEADER..HEADER + 10.0).contains(&after), "{above}: {after}");
    }
}

/// That there is less to scroll is told of if the view moves with it, wherever the pointer is.
// Mutation check: say nothing if something else has found out first.
#[test]
fn a_shorter_content_is_told_of() {
    fn fewer(m: &Model) -> View<Msg> {
        let content = rows(ROWS - m.above);
        framed(scrolled_window(content).on_scrolled(Msg::Scrolled))
    }
    for pointer in [100.0, 5.0] {
        let end = vec![at(50.0, 100.0), wheel(10_000.0), at(50.0, pointer)];
        let less = vec![ScriptStep::Message(Msg::Above(8))];
        let (_, seen, report) = run(fewer, steps(vec![settle(), end, settle(), less, settle()]));
        let scrolled: Vec<_> = seen
            .into_iter()
            .filter_map(|msg| match msg {
                Msg::Scrolled(to) => Some(to),
                _ => None,
            })
            .collect();
        let by = HEADER - alloc(&report, "rows").1;
        assert_eq!(scrolled.len(), 2, "{scrolled:?}");
        assert_eq!(scrolled[1], by);
        assert!(scrolled[1] < scrolled[0]);
    }
}
