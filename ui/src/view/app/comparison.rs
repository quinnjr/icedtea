//! A frame in which only what changed is made anew is the same as one that is made from nothing.
//!
//! [`Painting::Check`] says so after each step of an app that has a bit of everything, and to
//! which random things happen. Each seed is printed, and so are its steps; `ICEDTEA_SEED=n` has it
//! do more of one seed.

use super::*;
use crate::layout::Align;
use crate::view::builders::{
    BoxExt as _, OverlayExt, box_, button, expander, label, list_box, list_box_row, overlay,
    scrolled_window, widget,
};
use crate::widgets::Orientation;
use crate::widgets::button::button_from;
use crate::widgets::entry::entry;
use crate::widgets::headless::Headless;
use crate::widgets::image::image_named;
use crate::widgets::progress_bar::progress_bar;
use crate::widgets::spinner::{SpinnerExt as _, spinner};
use crate::widgets::text_view::text_view;
use crate::window::pointer::{Scroll, ScrollSource};

/// What the bundled sheets do not have, or not in a small window.
const EXTRA: &str = "\
.card { border-radius: 9px; padding: 6px; margin: 5px; box-shadow: 0 3px 7px 2px alpha(black, .4); }
.card:hover .inner { color: #c00; background-color: alpha(yellow, .3); }
.card:hover + label { text-decoration: underline; }
.inner { transition: color 150ms, background-color 150ms; }
.wide { padding: 0 11.5px; }
.first ~ * { font-style: italic; }
.row:hover { background-color: alpha(blue, .2); }
.row:hover label { font-weight: bold; }
.ring:focus-visible { outline: 3px solid #0a0; outline-offset: 6px; }
.moved { transform: translate(7px, 3px) rotate(4deg); }
.faint { opacity: .5; }
.soft { filter: blur(2px); }
.fading { transition: all 200ms linear; background-color: #ddd; }
.fading:hover, .fading.on { background-color: #d44; box-shadow: 0 0 12px 6px #d44; }
.late { transition: background-color 0s 300ms; background-color: #abc; }
.late.on { background-color: #cba; }
@keyframes beat { from { opacity: .2; } to { opacity: 1; } }
.beat { animation: beat 400ms linear infinite; }
";

const CLASSES: [&str; 9] = [
    "wide", "first", "moved", "faint", "soft", "on", "beat", "card", "ring",
];

const SIZE: (u32, u32) = (420, 360);

/// A small random generator: the same numbers for the same seed, on any system.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// A number below `end`.
    fn below(&mut self, end: usize) -> usize {
        usize::try_from(self.next() >> 16).unwrap_or(0) % end
    }

    fn one_of<T: Copy>(&mut self, all: &[T]) -> T {
        all[self.below(all.len())]
    }

    /// One time out of `n`.
    fn once_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }
}

#[derive(Clone, Debug)]
enum Msg {
    /// Add a class to a widget, or take it away.
    Class(usize, &'static str),
    AddRow(usize),
    RemoveRow(usize),
    Text(usize),
    Typed(String),
    Mode,
    Busy,
    /// Nothing turns or blinks.
    Rest,
    Progress(usize),
    Disable(usize),
    OpenPopup(usize),
    Opened(PopupKey),
    Closed(PopupKey),
    ClosePopup,
    ResizePopup(u32, u32),
    Focus(usize),
    Nothing,
}

const WIDGETS: usize = 7;

#[derive(Default)]
struct Model {
    classes: [Vec<&'static str>; WIDGETS],
    rows: Vec<u32>,
    made: u32,
    text: usize,
    typed: String,
    is_dark: bool,
    is_busy: bool,
    progress: usize,
    disabled: Option<usize>,
    popups: Vec<PopupKey>,
}

fn words(count: usize) -> String {
    let words = ["a", "text", "of", "some", "words", "that", "wraps"];
    let words: Vec<&str> = words.into_iter().cycle().take(count).collect();
    words.join(" ")
}

fn view(model: &Model) -> View<Msg> {
    let with = |index: usize, view: View<Msg>| {
        let view = view.id(&format!("w{index}"));
        let view = view.sensitive(model.disabled != Some(index));
        let classes = &model.classes[index];
        classes.iter().fold(view, |view, class| view.class(class))
    };
    let rows = model.rows.iter().map(|row| {
        let view = button(&format!("row {row}")).class("row");
        view.key(u64::from(*row))
            .on_click(Msg::Text(*row as usize % 9))
    });
    let card = ["in a card", "and more"].map(|it| label(it).class("inner"));
    let card = button_from(box_(Orientation::Vertical, card));
    let side = box_(
        Orientation::Vertical,
        [
            card.class("card"),
            label(&words(model.text)),
            with(0, button("a button").on_click(Msg::Progress(3))),
            with(
                1,
                button("fades")
                    .class("fading")
                    .tooltip("a tooltip")
                    .on_click(Msg::Busy),
            ),
            with(2, button("later").class("late").on_click(Msg::OpenPopup(1))),
            with(3, image_named("document-open")),
            spinner().spinning(model.is_busy),
            overlay(label("below")).overlay(label("on it").valign(Align::End)),
            progress_bar(model.progress as f64 / 10.0),
        ],
    );
    let list = ["one", "two", "three"].map(|it| list_box_row(label(it)));
    let main = box_(
        Orientation::Vertical,
        [
            with(4, entry(&model.typed)).on_change(|text| Msg::Typed(text.to_owned())),
            with(5, box_(Orientation::Vertical, rows)),
            list_box(list),
            expander("more", label("inside")),
            widget(Kind::Switch),
            widget(Kind::Scale),
            with(6, text_view("some lines\nof text\nto edit")),
        ],
    );
    let scroller = scrolled_window(main).hexpand(true).vexpand(true);
    box_(Orientation::Horizontal, [side, scroller]).spacing(4)
}

fn popup() -> View<Msg> {
    let items = ["cut", "copy", "paste"].map(|it| {
        let item = button(it).class("fading").class("ring");
        item.on_click(Msg::ClosePopup)
    });
    let item = button("more").class("card").on_click(Msg::OpenPopup(0));
    box_(Orientation::Vertical, items.into_iter().chain([item]))
}

fn update(model: &mut Model, msg: Msg) -> Cmd<Msg> {
    match msg {
        Msg::Class(index, class) => {
            let classes = &mut model.classes[index];
            match classes.iter().position(|it| *it == class) {
                Some(at) => drop(classes.remove(at)),
                None => classes.push(class),
            }
        }
        Msg::AddRow(at) => {
            model.made += 1;
            let at = at.min(model.rows.len());
            model.rows.insert(at, model.made);
        }
        Msg::RemoveRow(at) if at < model.rows.len() => drop(model.rows.remove(at)),
        Msg::RemoveRow(_) | Msg::Nothing => {}
        Msg::Text(count) => model.text = count,
        Msg::Typed(text) => model.typed = text,
        Msg::Mode => model.is_dark = !model.is_dark,
        Msg::Busy => model.is_busy = !model.is_busy,
        Msg::Rest => {
            model.is_busy = false;
            model.classes = <_>::default();
        }
        Msg::Progress(to) => model.progress = to,
        Msg::Disable(index) => {
            model.disabled = (model.disabled != Some(index)).then_some(index);
        }
        Msg::OpenPopup(at) if model.popups.len() < 2 => {
            let anchor = crate::layout::Rect::new(40.0 * at as f32, 20.5, 30.0, 20.0);
            return Cmd::OpenPopup {
                anchor: PopupAnchorPoint::Rect(anchor),
                positioner: Positioner::menu(anchor, (150, 190)),
                view: Rc::new(popup),
            };
        }
        Msg::OpenPopup(_) => {}
        Msg::Opened(key) => model.popups.push(key),
        Msg::Closed(key) => {
            let at = model.popups.iter().position(|it| *it == key);
            model.popups.truncate(at.unwrap_or(model.popups.len()));
        }
        Msg::ClosePopup => {
            if let Some(key) = model.popups.pop() {
                return Cmd::ClosePopup(key);
            }
        }
        Msg::ResizePopup(width, height) => {
            if let Some(key) = model.popups.last() {
                return Cmd::ResizePopup(*key, (width, height));
            }
        }
        Msg::Focus(index) => return Cmd::FocusId(format!("w{index}")),
    }
    Cmd::None
}

fn message(random: &mut Random) -> Msg {
    match random.below(18) {
        0..=3 => Msg::Class(random.below(WIDGETS), random.one_of(&CLASSES)),
        4 | 5 => Msg::AddRow(random.below(12)),
        6 | 7 => Msg::RemoveRow(random.below(12)),
        8 => Msg::Text(random.below(14)),
        9 => Msg::Mode,
        10 => Msg::Busy,
        11 => Msg::Progress(random.below(11)),
        12 => Msg::Disable(random.below(WIDGETS)),
        13 => Msg::OpenPopup(random.below(6)),
        14 => Msg::ClosePopup,
        15 => Msg::ResizePopup(80 + random.below(120) as u32, 60 + random.below(150) as u32),
        16 => Msg::Focus(random.below(WIDGETS)),
        _ => Msg::Nothing,
    }
}

/// Add something that happens to `steps`.
fn happen(random: &mut Random, steps: &mut Vec<ScriptStep<Msg>>, at: &mut (f64, f64)) {
    let press = |pressed| InputEvent::PointerButton {
        button: crate::window::pointer::BTN_LEFT,
        pressed,
        serial: 0,
        time_ms: 0,
    };
    let scroll = |dy: f32, source: ScrollSource, stop: bool| {
        InputEvent::Scroll(Scroll {
            dx: 0.0,
            dy,
            source,
            stop,
            time_ms: 0,
        })
    };
    let mut events = Vec::new();
    match random.below(24) {
        0..=5 => {
            let far = (
                random.below(SIZE.0 as usize * 4) as f64 / 4.0,
                random.below(SIZE.1 as usize * 4) as f64 / 4.0,
            );
            let near = (
                at.0 + random.below(9) as f64 - 4.0,
                at.1 + random.below(41) as f64 - 20.0,
            );
            *at = if random.once_in(2) { far } else { near };
            events.push(InputEvent::PointerMotion {
                x: at.0,
                y: at.1,
                time_ms: 0,
            });
        }
        6 | 7 => events.extend([press(true), press(false)]),
        8 => events.push(press(random.once_in(2))),
        9 => events.push(InputEvent::PointerLeave),
        10 => events.push(InputEvent::PointerEnter {
            x: at.0,
            y: at.1,
            serial: 0,
            target: SurfaceTarget::Window,
        }),
        11 | 12 => {
            let names = [
                "Tab",
                "Tab",
                "a",
                "b",
                "space",
                "BackSpace",
                "Left",
                "Down",
                "Return",
                "Escape",
                "End",
                "Page_Down",
            ];
            let name = random.one_of(&names);
            let mut key = Headless::key(name);
            key.utf8 = (name.len() == 1).then(|| name.to_owned());
            events.push(InputEvent::Key(key.clone()));
            key.pressed = false;
            events.push(InputEvent::Key(key));
        }
        13 | 14 => {
            let source = random.one_of(&[ScrollSource::Finger, ScrollSource::Wheel]);
            let dy = random.below(90) as f32 / 4.0 - 10.0;
            events.push(scroll(dy, source, false));
            if random.once_in(2) {
                events.push(scroll(0.0, source, true));
            }
        }
        15..=17 => {
            let times = [1, 16, 16, 16, 50, 149, 150, 200, 300, 600, 5000];
            let time = Duration::from_millis(random.one_of(&times));
            steps.push(ScriptStep::Advance(time));
        }
        18 => steps.push(ScriptStep::Hold(random.once_in(3))),
        19 => {
            let (name, roots) = match random.below(2) {
                0 => ("hicolor", Vec::new()),
                _ => ("MiniTheme", crate::icons::test_support::roots()),
            };
            let theme = IconTheme::with_name_and_roots(name, roots);
            steps.push(ScriptStep::Icons(Box::new(theme)));
        }
        20 | 21 => {
            // Two popups can be open, and one had to close for each other.
            let key = PopupKey::from_raw(random.below(4) as u64);
            *at = (random.below(150) as f64, random.below(190) as f64);
            steps.push(ScriptStep::Message(Msg::OpenPopup(random.below(6))));
            steps.push(ScriptStep::Event(InputEvent::PointerEnter {
                x: at.0,
                y: at.1,
                serial: 0,
                target: SurfaceTarget::Popup(key),
            }));
            for time in [0, 0, 60, 60, 300] {
                steps.push(ScriptStep::Advance(Duration::from_millis(time)));
            }
        }
        _ => {
            let message = message(random);
            steps.push(ScriptStep::Message(message));
        }
    }
    steps.extend(events.into_iter().map(ScriptStep::Event));
    if random.once_in(4) {
        // What is owed for the last one, and nothing else.
        steps.push(ScriptStep::Advance(Duration::ZERO));
    }
}

fn run(seed: u64, count: usize, painting: Painting, captures: bool, rest: usize) -> Frames {
    let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut steps = vec![
        ScriptStep::Event(InputEvent::keyboard_enter(0)),
        ScriptStep::Event(InputEvent::PointerEnter {
            x: 5.0,
            y: 5.0,
            serial: 0,
            target: SurfaceTarget::Window,
        }),
    ];
    let mut at = (5.0, 5.0);
    while steps.len() < count {
        happen(&mut random, &mut steps, &mut at);
        steps.extend(captures.then_some(ScriptStep::Capture));
    }
    if rest > 0 {
        steps.push(ScriptStep::Message(Msg::Rest));
        steps.push(ScriptStep::Advance(Duration::from_secs(10)));
        steps.extend((0..rest).map(|_| ScriptStep::Advance(Duration::ZERO)));
    }
    println!("ICEDTEA_SEED={seed}, {painting:?}");
    for (index, step) in steps.iter().enumerate() {
        println!("{index} {step:?}");
    }

    let sheet = |theme: &str| Rc::new(CompiledSheet::compile(&format!("{theme}\n{EXTRA}")));
    let light = sheet(crate::BUNDLED_ADWAITA_LIGHT);
    let dark = sheet(crate::BUNDLED_ADWAITA_DARK);
    let model = Model {
        rows: (100..109).collect(),
        text: 5,
        ..Model::default()
    };
    let mut app = App::new(model, update, view)
        .with_sheet_from(move |model| Rc::clone(if model.is_dark { &dark } else { &light }))
        .with_fonts(FontDatabase::probe_only())
        .with_icons(IconTheme::with_name_and_roots("hicolor", Vec::new()))
        .on_popup(|event| match event {
            PopupEvent::Opened(key) => Some(Msg::Opened(key)),
            PopupEvent::Dismissed(key) => Some(Msg::Closed(key)),
            PopupEvent::OpenFailed => None,
        });
    app.painting = painting;
    app.run_offscreen(SIZE, Rc::new(ManualClock::new()), steps)
        .expect("the offscreen loop runs")
}

/// The seeds, and how many steps of each.
fn seeds() -> Vec<(u64, usize)> {
    let seed = std::env::var("ICEDTEA_SEED").ok();
    match seed.and_then(|it| it.parse().ok()) {
        Some(seed) => vec![(seed, 400)],
        None => (1..=6).map(|seed| (seed, 120)).collect(),
    }
}

// Mutation check: have `run_offscreen` not touch the surfaces for another sheet or other icons,
// `touch_moved` leave out the window or the popups, `lay_out_surfaces` not heed what was touched,
// or `draw` forget a frame it skipped, or not write the third buffer.
#[test]
fn a_frame_is_the_same_as_one_made_from_nothing() {
    for (seed, count) in seeds() {
        run(seed, count, Painting::Check, false, 0);
    }
}

/// The comparison itself does some work at each frame that an app does not do by itself.
// Mutation check: have `lay_out` not lay out, or not paint, for the reason that it is given.
#[test]
fn an_app_looks_the_same_as_one_that_makes_everything_anew_each_time() {
    for (seed, count) in seeds() {
        let [some, all] =
            [Painting::Changes, Painting::All].map(|painting| run(seed, count, painting, true, 0));
        assert!(some.len() > count / 4, "{} frames", some.len());
        for index in 0..some.len() {
            let is_same = some.frames[index] == all.frames[index];
            assert!(is_same, "seed {seed}, frame {index}");
        }
    }
}

/// Once nothing happens or moves any more, and all that was owed is done, nothing is done at all.
// Mutation check: have `lay_out` owe one more layout for each one that finds the nodes changed,
// and the overlay take the class of its child away and give it back at each.
#[test]
fn an_app_at_rest_does_nothing() {
    for (seed, count) in seeds() {
        let work = |rest: usize| {
            let count_of = || (crate::layout::LAYOUTS.get(), frame::PAINTS.get());
            let before = count_of();
            run(seed, count, Painting::Changes, false, rest);
            let after = count_of();
            (after.0 - before.0, after.1 - before.1)
        };
        assert_eq!(work(8), work(16), "seed {seed}");
    }
}

/// What `last` costs after `steps`, in an app of a page beside a button that has five rows
/// and an expander in it: how many styles are resolved, and how often the window is laid out and
/// painted.
fn costs(
    extra: &str,
    steps: impl Fn() -> Vec<ScriptStep<()>>,
    last: impl Fn() -> ScriptStep<()>,
) -> (usize, usize, usize) {
    let css = format!(
        "window {{ background-color: #fff; }} box {{ padding: 0; }}
         button {{ min-height: 20px; padding: 5px; margin: 0; border: none; }}
         .page {{ min-height: 500px; }} {extra}"
    );
    let run = |with_last: bool| {
        let counts = || {
            (
                crate::css::computed::RESOLVES.get(),
                crate::layout::LAYOUTS.get(),
                frame::PAINTS.get(),
            )
        };
        let before = counts();
        let view = |(): &()| {
            let rows = (0..5).map(|row| button(&format!("row {row}")).class("row"));
            let page = (0..20).map(|line| label(&format!("line {line}")));
            let side = [
                box_(Orientation::Vertical, rows),
                expander("more", label("inside")),
            ];
            let side = button_from(box_(Orientation::Vertical, side)).valign(Align::Start);
            let page = box_(Orientation::Vertical, page).class("page");
            box_(Orientation::Horizontal, [side, page])
        };
        let mut app = App::new((), |(), ()| Cmd::None, view)
            .with_sheet(CompiledSheet::compile(&css))
            .with_fonts(FontDatabase::probe_only())
            .with_icons(IconTheme::with_name_and_roots("hicolor", Vec::new()));
        app.painting = Painting::Changes;
        let mut steps = steps();
        steps.extend(with_last.then(&last));
        app.run_offscreen((300, 500), Rc::new(ManualClock::new()), steps)
            .expect("the offscreen loop runs");
        let after = counts();
        (after.0 - before.0, after.1 - before.1, after.2 - before.2)
    };
    let (without, with) = (run(false), run(true));
    (with.0 - without.0, with.1 - without.1, with.2 - without.2)
}

/// The pointer at `y` px on the rows, which are 30 px each and in the middle of the window.
fn pointer_at(y: f64) -> ScriptStep<()> {
    ScriptStep::Event(InputEvent::PointerMotion {
        x: 120.0,
        y,
        time_ms: 0,
    })
}

/// The pointer comes to the second row, and all that is owed for that is done.
fn on_the_second_row() -> Vec<ScriptStep<()>> {
    let enter = ScriptStep::Event(InputEvent::PointerEnter {
        x: 120.0,
        y: 45.0,
        serial: 0,
        target: SurfaceTarget::Window,
    });
    let settle = (0..3).map(|_| ScriptStep::Advance(Duration::ZERO));
    std::iter::once(enter).chain(settle).collect()
}

/// A pointer that goes to the next row restyles that one, the one it was on, and those after it
/// by the way: a rule can have them follow it with `+` or `~`.
// Mutation check: restyle all nodes, or all below one that has other states and then the same
// again, as does the button that both rows are in.
#[test]
fn a_pointer_that_goes_to_the_next_row_restyles_no_more_than_the_rows() {
    let hover = ".row:hover { background-color: #00f; }";
    let (styles, _, paints) = costs(hover, on_the_second_row, || pointer_at(75.0));
    // Four rows, each with its label.
    assert_eq!((styles, paints), (8, 1));
}

/// A pointer that moves on what it is on already changes nothing, so nothing is made anew.
// Mutation check: have `is_passing` say no, or a button that it follows the pointer.
#[test]
fn a_pointer_that_moves_within_a_row_costs_nothing() {
    let hover = ".row:hover { background-color: #00f; }";
    assert_eq!(
        costs(hover, on_the_second_row, || pointer_at(50.0)),
        (0, 0, 0)
    );
}

/// It can change what a widget draws by itself, or what is dragged.
// Mutation check: have `is_passing` not ask the widgets, or not whether a button is held.
#[test]
fn a_pointer_that_moves_on_any_other_widget_or_with_a_button_held_repaints() {
    let paints = |steps: &dyn Fn() -> Vec<ScriptStep<()>>, y| costs("", steps, || pointer_at(y)).2;
    let settled = |first: ScriptStep<()>| {
        let settle = (0..3).map(|_| ScriptStep::Advance(Duration::ZERO));
        let steps = on_the_second_row().into_iter().chain([first]);
        steps.chain(settle).collect::<Vec<_>>()
    };
    let press = || {
        ScriptStep::Event(InputEvent::PointerButton {
            button: crate::window::pointer::BTN_LEFT,
            pressed: true,
            serial: 0,
            time_ms: 0,
        })
    };
    assert_eq!(
        paints(&|| settled(pointer_at(160.0)), 165.0),
        1,
        "an expander"
    );
    assert_eq!(
        paints(&|| settled(press()), 50.0),
        1,
        "a button that is held"
    );
}

/// A row that is only of another colour is where it was, and as large. One with more padding is
/// not.
// Mutation check: say that any style lays out alike, or none.
#[test]
fn a_row_of_another_colour_is_not_laid_out() {
    let layouts = |hover: &str| costs(hover, on_the_second_row, || pointer_at(75.0)).1;
    assert_eq!(layouts(".row:hover { background-color: #00f; }"), 0);
    assert_eq!(layouts(".row:hover { padding: 6px; }"), 1);
}
