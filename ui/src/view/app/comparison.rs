//! A frame in which only what changed is made anew is the same as one that is made from nothing.
//!
//! [`Painting::Check`] says so after each step of an app that has a bit of everything, and to
//! which random things happen. Each seed is printed, and so are its steps; `ICEDTEA_SEED=n` has it
//! do more of one seed, and `n-m` of all from the one to the other.
//!
//! Known: with 400 steps, the seeds 17 (at 1.75), 18 (at 1.25) and 42 differ by at most 2 of 255 in one or two
//! pixels, and there is no tolerance for that on purpose.

use super::*;
use crate::layout::Align;
use crate::view::builders::{
    BoxExt as _, OverlayExt, StackExt as _, box_, button, center_box, expander, frame, label,
    list_box, list_box_row, overlay, scrolled_window, stack, stack_page, widget,
};
use crate::widgets::Orientation;
use crate::widgets::button::button_from;
use crate::widgets::check_button::check_button;
use crate::widgets::drawing_area::drawing_area;
use crate::widgets::drop_down::drop_down;
use crate::widgets::editable_label::editable_label;
use crate::widgets::entry::entry;
use crate::widgets::headless::Headless;
use crate::widgets::image::image_named;
use crate::widgets::label::LabelExt as _;
use crate::widgets::level_bar::level_bar;
use crate::widgets::link_button::link_button;
use crate::widgets::password_entry::password_entry;
use crate::widgets::picture::{DecodedPicture, picture, picture_sized};
use crate::widgets::progress_bar::progress_bar;
use crate::widgets::search_entry::search_entry;
use crate::widgets::separator::separator;
use crate::widgets::spin_button::spin_button;
use crate::widgets::spinner::{SpinnerExt as _, spinner};
use crate::widgets::text_view::text_view;
use crate::widgets::toggle_button::toggle_button;
use crate::window::keyboard::{KeyEvent, Mods};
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
.ring:focus-visible { outline: 3px solid #0a0; outline-offset: 6px; }
.moved { transform: translate(7px, 3px) rotate(4deg); }
.faint { opacity: .5; }
.soft { filter: blur(2px); }
.fading { transition: all 200ms linear; background-color: #ddd; }
.glow { box-shadow: -70px 60px 4px 2px alpha(#08f, .5); transition: box-shadow 150ms; }
.glow:hover { box-shadow: 90px 70px 8px 6px alpha(#f80, .5); }
.halo:hover { outline: 4px dashed #0a8; outline-offset: 60px; }
.moved:hover { transform: none; }
.faint:hover { opacity: 1; }
.soft:hover { filter: none; }
.fading:hover, .fading.on { background-color: #d44; box-shadow: 0 0 12px 6px #d44; }
.late { transition: background-color 0s 300ms; background-color: #abc; }
.late.on { background-color: #cba; }
@keyframes beat { from { opacity: .2; } to { opacity: 1; } }
.beat { animation: beat 400ms linear infinite; }
.big { font-size: 1.3em; padding: .4em; margin: .2rem; }
.big label { min-width: 3em; border-left: .3em solid #08c; }
.row:not(.on):hover label { color: #a0f; }
.row:nth-child(2n) { background-color: alpha(green, .1); }
.row:nth-child(3n + 1) label { letter-spacing: 1px; }
.row:last-child { border-bottom: 2px solid #f80; }
.row:last-child label { color: #a40; }
.edge { border: 1px solid #08c; min-height: 40px; }
.edge .row { margin: 0; border: none; border-radius: 0; }
box:empty { min-height: 9px; background-color: #fc0; }
picture { min-width: 60px; min-height: 50px; }
.toolbar.osd.bottom { border-radius: 9px; background-color: #446; color: #fff; }
.toolbar:hover { background-color: #668; }
.target:drop(active) { background-color: #0c8; }
";

/// A pointer on a row changes more than how that is painted.
const WIDE_HOVER: &str = ".row:hover label { font-weight: bold; }";

/// Something is drawn far from its button, and takes its time to come and go. The sheets have
/// shadows for a button, which this goes before.
const FAR_HOVER: &str = "\
button.focusable.focusable { transition: box-shadow 200ms linear; }
button.focusable.focusable:hover { box-shadow: 0 0 0 80px alpha(#0c8, .5); }
";

const CLASSES: [&str; 12] = [
    "wide", "first", "moved", "faint", "soft", "on", "beat", "card", "ring", "big", "glow", "halo",
];

const SIZE: (u32, u32) = (420, 360);

/// Those that an output has, in 120ths, and one that is none of them.
const SCALES: [Scale; 6] = [
    Scale::ONE,
    Scale::from_120ths(150),
    Scale::from_120ths(180),
    Scale::from_120ths(210),
    Scale::from_120ths(240),
    Scale::from_120ths(137),
];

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
    /// Nothing moves by itself, but all looks as it did.
    Calm,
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
    /// Which of the two pages it has.
    has_others: bool,
    /// That is not in a scroller.
    is_plain: bool,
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
    // Nothing is between the rows and the borders around them.
    let rows_at_edge = ["up to", "the edge"].map(|it| button(it).class("row"));
    let at_edge = scrolled_window(box_(Orientation::Vertical, rows_at_edge)).class("edge");
    let side = box_(
        Orientation::Vertical,
        [
            card.class("card"),
            box_(Orientation::Vertical, [at_edge]).class("edge"),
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
    let main = if model.has_others {
        others(model, rows, with)
    } else {
        box_(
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
        )
    };
    // A scroller has all painted once more after each layout.
    let main = if model.is_plain {
        main
    } else {
        scrolled_window(main).vexpand(true)
    };
    box_(Orientation::Horizontal, [side, main.hexpand(true)]).spacing(4)
}

/// A red picture or a blue one, larger than the button it is in.
fn pixels(is_red: bool) -> DecodedPicture {
    let colour = if is_red {
        [200, 0, 0, 255]
    } else {
        [0, 0, 200, 128]
    };
    let pixels = icedtea_contract::Pixels::new(4, 3, colour.repeat(12));
    DecodedPicture::from_pixels(pixels.expect("they are all there"), 64).expect("a picture")
}

/// One of two pictures, or what is drawn by a callback: all three by the same widget.
fn drawing<M: Clone + 'static>(number: usize) -> View<M> {
    match number % 3 {
        2 => drawing_area(|canvas, at, _| {
            let colour = crate::css::value::Rgba {
                r: 0.0,
                g: 0.5,
                b: 0.0,
                a: 1.0,
            };
            canvas.draw_rect(&at.to_skia(), &crate::paint::fill_paint(colour));
        })
        .width_request(21)
        .height_request(17),
        n => picture_sized(&pixels(n == 0), 21, 17),
    }
}

/// The widgets that are not on the first page.
fn others(
    model: &Model,
    rows: impl Iterator<Item = View<Msg>>,
    with: impl Fn(usize, View<Msg>) -> View<Msg>,
) -> View<Msg> {
    let link = label("with a <a href=\"https://localhost\">link</a> in it");
    let pages = [("0", "a page"), ("1", "another page")];
    let pages = pages.map(|(name, text)| stack_page(name, name, label(text)));
    let shown = if model.text.is_multiple_of(2) {
        "0"
    } else {
        "1"
    };
    let bar = button("on it").class("toolbar").class("osd");
    let sides = ["start", "middle", "end"].map(|it| button(it).class("row"));
    let [start, middle, end] = sides;
    box_(
        Orientation::Vertical,
        [
            with(4, drop_down(&["first", "second", "third"])),
            with(5, box_(Orientation::Vertical, rows)),
            center_box(start, middle, end),
            check_button("to check"),
            button_from(drawing(model.text)).class("row"),
            separator(Orientation::Horizontal),
            with(6, toggle_button("to toggle")),
            frame(link.markup(true).on_activate_link(|_| Msg::Busy)),
            level_bar(model.progress as f64 / 10.0),
            link_button("https://localhost", "a link"),
            stack(pages).visible_child(shown),
            overlay(picture(std::path::Path::new("/nonexistent.png"))).overlay(bar.valign(
                if model.is_busy {
                    Align::End
                } else {
                    Align::Fill
                },
            )),
            button("to drag").drag_source("dragged"),
            button("to drop on")
                .class("target")
                .drop_accept("text/plain")
                .on_drop(|_| Msg::Progress(7)),
        ],
    )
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
        Msg::Calm => {
            model.is_busy = false;
            for classes in &mut model.classes {
                classes.retain(|class| *class != "beat");
            }
        }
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

/// The pointer moves, and time goes by. Only what it is on changes then, and is painted. Now and
/// then something else is laid out while that is on its way.
fn point(random: &mut Random, steps: &mut Vec<ScriptStep<Msg>>, at: &mut (f64, f64)) {
    let time = random.one_of(&[0, 0, 8, 16, 50, 150, 400]);
    if random.once_in(3) {
        steps.push(ScriptStep::Hold(random.once_in(4)));
    }
    if random.once_in(3) {
        *at = (
            random.below(SIZE.0 as usize) as f64,
            random.below(SIZE.1 as usize) as f64,
        );
    } else {
        at.0 += random.below(21) as f64 - 10.0;
        at.1 += random.below(61) as f64 - 30.0;
    }
    if random.once_in(3) {
        steps.push(ScriptStep::Later(Duration::from_millis(time)));
    }
    steps.push(ScriptStep::Event(InputEvent::PointerMotion {
        x: at.0,
        y: at.1,
        time_ms: 0,
    }));
    steps.push(ScriptStep::Advance(Duration::from_millis(time)));
    if random.once_in(4) {
        let text = Msg::Text(random.below(14));
        let message = if random.once_in(2) {
            // What it was on goes back, and nothing else is under it wherever that is then.
            steps.push(ScriptStep::Advance(Duration::from_millis(200)));
            steps.push(ScriptStep::Event(InputEvent::PointerLeave));
            steps.push(ScriptStep::Advance(Duration::from_millis(10)));
            text
        } else {
            let row = random.below(4);
            match random.below(3) {
                0 => Msg::AddRow(row),
                1 => Msg::RemoveRow(row),
                _ => text,
            }
        };
        steps.push(ScriptStep::Message(message));
        for time in [random.one_of(&[0, 40]), 40, 40, 200] {
            steps.push(ScriptStep::Advance(Duration::from_millis(time)));
        }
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
    match random.below(27) {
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
        20 => {
            let side =
                |side: u32, random: &mut Random| side / 2 + random.below(side as usize) as u32;
            let size = (side(SIZE.0, random), side(SIZE.1, random));
            steps.push(ScriptStep::Output(size, random.one_of(&SCALES)));
        }
        21 | 22 => {
            // Something is dragged, or the text of an entry is.
            events.push(press(true));
            for _ in 0..4 {
                at.1 += random.below(50) as f64 - 12.0;
                events.push(InputEvent::PointerMotion {
                    x: at.0,
                    y: at.1,
                    time_ms: 0,
                });
            }
            events.push(press(false));
        }
        23 | 24 => {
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
    // Each seed has one that it is at for longer.
    let scale = SCALES[usize::try_from(seed).unwrap_or(0) % SCALES.len()];
    steps.push(ScriptStep::Output(SIZE, scale));
    let mut at = (5.0, 5.0);
    let mut was_calm = false;
    while steps.len() < count {
        let is_calm = steps.len() % 60 >= 20;
        if is_calm && !was_calm {
            steps.push(ScriptStep::Message(Msg::Calm));
            steps.push(ScriptStep::Advance(Duration::from_secs(10)));
        }
        was_calm = is_calm;
        if is_calm {
            point(&mut random, &mut steps, &mut at);
        } else {
            happen(&mut random, &mut steps, &mut at);
        }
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

    let hover = match seed % 4 {
        0 => "",
        1 => FAR_HOVER,
        _ => WIDE_HOVER,
    };
    let sheet = |theme: &str| {
        let css = format!("{theme}\n{EXTRA}\n{hover}");
        Rc::new(CompiledSheet::compile(&css))
    };
    let light = sheet(crate::BUNDLED_ADWAITA_LIGHT);
    let dark = sheet(crate::BUNDLED_ADWAITA_DARK);
    let model = Model {
        rows: (100..109).collect(),
        text: 5,
        has_others: seed.is_multiple_of(2),
        is_plain: seed % 4 == 1,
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
    let some = std::env::var("ICEDTEA_SEED").unwrap_or_default();
    let (first, last) = some.split_once('-').unwrap_or((&some, &some));
    match (first.parse::<u64>(), last.parse()) {
        (Ok(first), Ok(last)) => (first..=last).map(|seed| (seed, 400)).collect(),
        _ => (1..=8).map(|seed| (seed, 180)).collect(),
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
        assert!(some.len() > count / 6, "{} frames", some.len());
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

/// What an app shows after `steps`, and the same one that makes everything anew each time.
fn last_frames<M: Clone + 'static>(
    model: M,
    css: [&str; 2],
    is_second: fn(&M) -> bool,
    update: fn(&mut M, M) -> Cmd<M>,
    view: fn(&M) -> View<M>,
    steps: impl Fn() -> Vec<ScriptStep<M>>,
) -> [Vec<u8>; 2] {
    let sheets = css.map(|css| Rc::new(CompiledSheet::compile(css)));
    [Painting::Changes, Painting::All].map(|painting| {
        let sheets = sheets.clone();
        let mut app = App::new(model.clone(), update, view)
            .with_sheet_from(move |model| Rc::clone(&sheets[usize::from(is_second(model))]))
            .with_fonts(FontDatabase::probe_only())
            .with_icons(IconTheme::with_name_and_roots("hicolor", Vec::new()));
        app.painting = painting;
        let steps = steps().into_iter().chain([ScriptStep::Capture]).collect();
        let shown = app.run_offscreen((200, 120), Rc::new(ManualClock::new()), steps);
        let mut shown = shown.expect("the offscreen loop runs");
        shown.frames.pop().expect("the last one")
    })
}

fn to<M>(model: &mut M, next: M) -> Cmd<M> {
    *model = next;
    Cmd::None
}

const BARS: &str = "\
window { background-color: #fff; }
scrolledwindow { min-width: 90px; }
button { min-height: 20px; padding: 5px; margin: 0; border: none; }
scrollbar { background-color: #eee; }
slider { min-width: 8px; min-height: 8px; background-color: #333; }
.row:hover { background-color: #00f; }
";

/// `rows` rows in a scroller, a new one above the others, and the first of them next to it.
fn rows(rows: &usize) -> View<usize> {
    let column = |shown| {
        let rows = (0..*rows).rev().take(shown);
        let rows = rows.map(|row| button("row").class("row").key(row as u64));
        box_(Orientation::Vertical, rows)
    };
    box_(
        Orientation::Horizontal,
        [column(3), scrolled_window(column(*rows))],
    )
}

/// As many frames as it takes until nothing is owed.
fn rest() -> impl Iterator<Item = ScriptStep<usize>> {
    (0..8).map(|_| ScriptStep::Advance(Duration::ZERO))
}

/// The slider of a scroller goes where it belongs only at the frame after the one that moved what
/// it is for. A pointer that finds another row under it in the first has it laid out twice.
// Mutation check: have `lay_out_surfaces` keep only what the second layout owes.
#[test]
fn a_layout_that_is_owed_is_so_after_the_pointer_is_on_something_else() {
    let steps = || {
        let on_it = ScriptStep::Event(InputEvent::PointerEnter {
            x: 50.0,
            y: 60.0,
            serial: 0,
            target: SurfaceTarget::Window,
        });
        let more = ScriptStep::Message(10);
        let once = ScriptStep::Advance(Duration::ZERO);
        let steps = std::iter::once(on_it).chain(rest());
        steps.chain([more, once]).collect()
    };
    let [is, want] = last_frames(9, [BARS; 2], |_| false, to, rows, steps);
    assert!(is == want, "the slider is where it was");
}

/// A widget that had something else to draw shows what it has now.
// Mutation checks: have `DrawingAreaC` keep its picture when it is given a callback, or another
// picture.
#[test]
fn a_drawing_that_is_replaced_is_not_shown() {
    let shown = |first: usize, then: Option<usize>| {
        let app = App::new(first, to, |number: &usize| drawing(*number))
            .with_sheet(CompiledSheet::compile(""))
            .with_fonts(FontDatabase::probe_only())
            .with_icons(IconTheme::with_name_and_roots("hicolor", Vec::new()));
        let mut steps = vec![ScriptStep::Advance(Duration::ZERO)];
        steps.extend(then.map(ScriptStep::Message));
        steps.extend([ScriptStep::Advance(Duration::ZERO), ScriptStep::Capture]);
        let frames = app.run_offscreen((40, 30), Rc::new(ManualClock::new()), steps);
        frames.expect("it runs").frames
    };
    for (first, then) in [(0, 1), (0, 2), (1, 0), (2, 0)] {
        assert!(shown(first, None) != shown(then, None), "{first} {then}");
        assert!(
            shown(first, Some(then)) == shown(then, None),
            "{then} after {first}"
        );
    }
}

/// An overlay tells its child on which side it is as it is laid out, after that was styled.
// Mutation check: have `Tree::lay_out` owe nothing for a layout that moved nothing.
#[test]
fn a_child_of_an_overlay_is_styled_for_its_new_side() {
    let css = "window { background-color: #fff; } .on { min-height: 40px; background-color: #ccc; }
               .on.bottom { background-color: #0a0; }";
    let view = |is_down: &bool| {
        let side = if *is_down { Align::End } else { Align::Fill };
        let below = label("below").class("on");
        overlay(below).overlay(label("on it").class("on").valign(side))
    };
    let steps = || vec![ScriptStep::Message(true)];
    let [is, want] = last_frames(false, [css; 2], |_| false, to, view, steps);
    assert!(is == want, "it is styled for the old one");
}

/// The bar of a scroller places its slider by the margins of that, at the frame after another
/// sheet has come.
// Mutation check: have `Shown::laid_out` not say that what has moved is to be painted.
#[test]
fn a_slider_that_another_sheet_moves_is_painted_there() {
    let other = format!("{BARS} slider {{ margin-top: 6px; margin-bottom: 6px; }}");
    // Only up to the frame of the move: the scroller has another one after that.
    let steps = || {
        let other = ScriptStep::Message(21);
        let once = ScriptStep::Advance(Duration::ZERO);
        rest().chain([other, once]).collect()
    };
    let is_second = |rows: &usize| *rows == 21;
    let view = |_: &usize| rows(&20);
    let [is, want] = last_frames(20, [BARS, &other], is_second, to, view, steps);
    assert!(is == want, "the slider is painted where it was");
}

const SCENE: (u32, u32) = (300, 200);

/// Two buttons, the first of which has space around it, and a picture that draws far past its box.
fn two_buttons((): &()) -> View<()> {
    let far = drawing_area(|canvas, at, _| {
        let at = crate::layout::Rect::new(at.x + 60.0, at.y, 200.0, 20.0);
        let colour = crate::css::value::Rgba {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        };
        canvas.draw_rect(&at.to_skia(), &crate::paint::fill_paint(colour));
    });
    let row = [far.class("far"), button("b").class("b")];
    let row = box_(Orientation::Horizontal, row)
        .halign(Align::Start)
        .class("line");
    let first = button("a").class("a").halign(Align::Center);
    box_(Orientation::Vertical, [first, row]).class("page")
}

/// A text that is laid out over a small button, and past that and its overlay below another.
fn a_long_text((): &()) -> View<()> {
    let text = label("a text that is a good deal longer than that");
    let row = [overlay(button("a")).overlay(text), button("b").class("b")];
    let row = box_(Orientation::Horizontal, row).halign(Align::Start);
    box_(Orientation::Vertical, [row]).class("page")
}

/// Rows that are taller than their scroller, which has something above and below it.
fn many_rows((): &()) -> View<()> {
    let rows = (0..30).map(|row| button(&format!("row {row}")).class("a"));
    let rows = scrolled_window(box_(Orientation::Vertical, rows));
    let page = [label("above"), rows.vexpand(true), label("below")];
    box_(Orientation::Vertical, page).class("page")
}

/// A list that is open over more than the scroller that it is in.
fn a_list((): &()) -> View<()> {
    let list = drop_down(&["first", "second", "third", "fourth"]).class("a");
    let scroller = scrolled_window(box_(Orientation::Vertical, [list]));
    let page = [scroller.class("low"), label("below")];
    box_(Orientation::Vertical, page).class("page")
}

/// What `view` shows after each of `steps` is the same as if it were made from nothing. Gives how
/// much of the surface was painted for all but the first of them, in percent of what that takes.
fn painted(css: &str, view: fn(&()) -> View<()>, steps: &[Step]) -> usize {
    let mut painted = SCALES.map(|scale| painted_at(scale, css, view, steps));
    let at_one = painted[0];
    // The same parts, but for what there is to round.
    painted.sort_unstable();
    let (least, most) = (painted[0], painted[SCALES.len() - 1]);
    assert!(most <= least * 103 / 100 + 3, "{painted:?} with {css}");
    at_one
}

fn painted_at(scale: Scale, css: &str, view: fn(&()) -> View<()>, steps: &[Step]) -> usize {
    let css = format!(
        "window {{ background-color: #fff; }}
         .page {{ min-width: {}px; min-height: {}px; }}
         scrolledwindow {{ min-width: 300px; }}
         .low {{ min-height: 40px; }}
         button {{ min-width: 20px; min-height: 20px; padding: 0; border: none; }}
         .a {{ background-color: #ccc; }}
         box > .a {{ margin: 0; }}
         slider {{ min-width: 8px; min-height: 8px; background-color: #333; }}
         popover {{ background-color: #eee; }}
         {css}",
        SCENE.0, SCENE.1
    );
    let sheet = Rc::new(CompiledSheet::compile(&css));
    let run = |painting: Painting| {
        let sheet = Rc::clone(&sheet);
        let mut app = App::new((), |(), ()| Cmd::None, view)
            .with_sheet_from(move |()| Rc::clone(&sheet))
            .with_fonts(FontDatabase::probe_only())
            .with_icons(IconTheme::with_name_and_roots("hicolor", Vec::new()));
        app.painting = painting;
        let steps = steps.iter().flat_map(|step| {
            let mut one = step.script();
            one.push(ScriptStep::Capture);
            one
        });
        let before = frame::PIXELS.get();
        let steps = std::iter::once(ScriptStep::Output(SCENE, scale)).chain(steps);
        let shown = app.run_offscreen(SCENE, Rc::new(ManualClock::new()), steps.collect());
        let shown = shown.expect("the offscreen loop runs").frames;
        (shown, frame::PIXELS.get() - before)
    };
    let ((is, some), (want, _)) = (run(Painting::Changes), run(Painting::All));
    for (index, (is, want)) in is.iter().zip(&want).enumerate() {
        assert!(
            is == want,
            "after {:?} at {scale:?} with {css}",
            &steps[..=index]
        );
    }
    let all = scale.buffer_size(SCENE);
    some * 100 / (all.0 as usize * all.1 as usize)
}

#[derive(Clone, Copy, Debug)]
enum Step {
    /// The pointer goes there, and nothing is owed any more.
    To(f64, f64),
    Click,
    /// A key is hit, with others held or not.
    Key(Mods, u32),
    Scroll(f32),
    /// Some ms go by.
    Wait(u64),
}

impl Step {
    fn script(self) -> Vec<ScriptStep<()>> {
        let press = |pressed| InputEvent::PointerButton {
            button: crate::window::pointer::BTN_LEFT,
            pressed,
            serial: 0,
            time_ms: 0,
        };
        let events = match self {
            Step::To(x, y) => vec![
                InputEvent::PointerEnter {
                    x,
                    y,
                    serial: 0,
                    target: SurfaceTarget::Window,
                },
                InputEvent::PointerMotion { x, y, time_ms: 0 },
            ],
            Step::Click => {
                let enter = InputEvent::KeyboardEnter {
                    serial: 0,
                    target: SurfaceTarget::Window,
                };
                vec![enter, press(true), press(false)]
            }
            Step::Key(mods, sym) => {
                let keysym = xkbcommon::xkb::Keysym::from(sym);
                let key = |pressed| {
                    InputEvent::Key(KeyEvent {
                        keycode: 0,
                        keysym,
                        base: keysym,
                        utf8: Some(xkbcommon::xkb::keysym_to_utf8(keysym)),
                        mods,
                        consumed: Mods::empty(),
                        pressed,
                        repeat: false,
                        serial: 0,
                        time_ms: 0,
                    })
                };
                vec![key(true), key(false)]
            }
            Step::Scroll(dy) => vec![InputEvent::Scroll(Scroll {
                dx: 0.0,
                dy,
                source: ScrollSource::Wheel,
                stop: true,
                time_ms: 0,
            })],
            Step::Wait(ms) => return vec![ScriptStep::Advance(Duration::from_millis(ms))],
        };
        let settle = (0..4).map(|_| ScriptStep::Advance(Duration::ZERO));
        events
            .into_iter()
            .map(ScriptStep::Event)
            .chain(settle)
            .collect()
    }
}

/// A caret that is a block is painted, and goes, with nothing left of it: in every kind of field,
/// and past the end of what is in there, where something else is painted anew that it is on.
// Mutation check: say of an editable label that it draws in its content only.
#[test]
fn a_block_for_a_caret_leaves_nothing_behind() {
    use xkbcommon::xkb::keysyms::{
        KEY_BackSpace, KEY_End, KEY_Home, KEY_Insert, KEY_Right, KEY_Tab, KEY_i,
    };
    fn page(field: View<()>) -> View<()> {
        let row = [field, button("b")].map(|it| it.valign(Align::Start));
        let row = box_(Orientation::Horizontal, row)
            .halign(Align::Start)
            .valign(Align::Start);
        box_(Orientation::Vertical, [row]).class("page")
    }
    let fields: [fn(&()) -> View<()>; 5] = [
        |()| page(entry("i")),
        |()| page(search_entry("i")),
        |()| page(password_entry("i")),
        |()| page(spin_button(5.0, 0.0, 9.0)),
        |()| page(editable_label("i")),
    ];
    // A button that is under the block, and further from the field than what is painted with either.
    let css = "entry, search, password, spinbutton, editablelabel { font-size: 220px; }
        button { background: none; margin: 0 0 0 106px; }
        button:hover { background: rgba(0, 0, 255, .3); }";
    let step = |key| Step::Key(Mods::empty(), key);
    let select = Step::Key(Mods::SHIFT, KEY_Right);
    let away = Step::To(290.0, 190.0);
    let mut steps = vec![Step::To(10.0, 100.0), Step::Click, away];
    let before = steps.len();
    steps.extend([KEY_Insert, KEY_Home, KEY_i, KEY_BackSpace, KEY_i, KEY_Home].map(step));
    steps.extend([select, step(KEY_End)]);
    // That is where the button is, for each of them.
    let over = (0..30).map(|x| Step::To(f64::from(x) * 10.0, 10.0));
    let over: Vec<_> = over.chain([away]).collect();
    steps.extend(&over);
    steps.push(step(KEY_Insert));
    steps.extend(&over);
    // The focus goes elsewhere, and the block with it.
    steps.extend([KEY_Insert, KEY_Tab].map(step));
    steps.extend(&over);
    for field in fields {
        let nothing = painted(css, field, &steps[..before]);
        assert!(painted(css, field, &steps) > nothing, "it has no keys");
    }
}

/// All that a node draws goes when it does, however far from its box, and comes with it.
///
/// The first frame is all of it, and so are the ones that a click leads to.
// Mutation check: in `Tree::drawn`, leave out the old style; in `render::drawn`, the outline or
// either kind of shadow.
#[test]
fn what_is_drawn_far_from_its_box_comes_and_goes() {
    use Step::*;
    let steps = [
        To(9., 9.),
        To(150., 50.),
        To(9., 9.),
        To(150., 50.),
        Wait(16),
    ];
    let place = ".a { margin-top: 80px; }";
    for hover in [
        ".a:hover { background-color: #f00; }",
        ".a:hover { outline: 3px solid #f00; outline-offset: 60px; }",
        ".a { box-shadow: -80px -50px 6px 3px #00f; } .a:hover { box-shadow: 80px 60px 5px #0a0; }",
        ".a:hover { box-shadow: 0 0 12px 60px #0a0; }",
        ".a:hover { text-shadow: 90px -30px 2px #00f; }",
    ] {
        let percent = painted(&format!("{place} {hover}"), two_buttons, &steps);
        assert!((101..400).contains(&percent), "{percent} % for {hover}");
    }
}

/// What moves by itself is drawn somewhere else than at the last frame.
// Mutation check: in `damage_moved`, do not keep where it is, or do not paint where it was.
#[test]
fn a_shadow_on_its_way_leaves_nothing_behind() {
    use Step::*;
    let css = ".a { margin-top: 80px; transition: box-shadow 200ms linear; }
               .a:hover { box-shadow: 0 0 6px 60px #0a0; }";
    let way = [Wait(50), Wait(50), Wait(70), Wait(50), Wait(50)];
    let back = [To(9., 9.)].into_iter().chain(way);
    let steps = [To(9., 9.), To(150., 50.)]
        .into_iter()
        .chain(way)
        .chain(back);
    // It turns round on its way, too.
    let turns = [
        To(150., 50.),
        Wait(120),
        To(9., 9.),
        Wait(60),
        Wait(60),
        Wait(60),
    ];
    let steps: Vec<Step> = steps.chain(turns).collect();
    let percent = painted(css, two_buttons, &steps);
    assert!(percent < 1500, "{percent} %");
}

/// It is somewhere else, too, once something has come before it.
// Mutation check: have `lay_out` keep where it is before all is laid out.
#[test]
fn a_shadow_on_its_way_that_is_moved_leaves_nothing_behind() {
    let css = "window { background-color: #fff; } .new { min-width: 110px; }
               button { min-width: 20px; min-height: 20px; padding: 0; margin: 0; border: none; }
               button { background-color: #ccc; transition: box-shadow 200ms linear; }
               button:hover { box-shadow: 0 0 0 70px #0a0; }";
    let view = |has_more: &bool| {
        let more = has_more.then(|| label("").class("new").key(1_u64));
        let all = more.into_iter().chain([button("a").key(2_u64)]);
        box_(Orientation::Horizontal, all).halign(Align::Start)
    };
    let advance = |ms| ScriptStep::Advance(Duration::from_millis(ms));
    for after in [&[40][..], &[40, 40, 200]] {
        let steps = || {
            let on_it = ScriptStep::Event(InputEvent::PointerEnter {
                x: 10.0,
                y: 60.0,
                serial: 0,
                target: SurfaceTarget::Window,
            });
            let settle = [0, 0, 300, 0, 0].map(advance);
            let leave = ScriptStep::Event(InputEvent::PointerLeave);
            let more = [advance(10), ScriptStep::Message(true)];
            let steps = std::iter::once(on_it).chain(settle).chain([leave]);
            steps
                .chain(more)
                .chain(after.iter().map(|ms| advance(*ms)))
                .collect()
        };
        let [is, want] = last_frames(false, [css; 2], |_| false, to, view, steps);
        assert!(is == want, "after {after:?} ms");
    }
}

/// What has come to its end is painted there, even if something in it is another at that moment.
// Mutation check: have `damage_moved` ask what has moved only after what was restyled.
#[test]
fn the_end_of_a_way_is_painted_with_something_else() {
    let css = "window { background-color: #fff; } box { padding: 0; }
               button { min-width: 20px; min-height: 20px; padding: 0; margin: 0; border: none; }
               .line { transition: box-shadow 200ms linear; }
               .line:hover { box-shadow: 0 0 0 70px #0a0; }
               .b:hover { background-color: #f00; }";
    let view = |(): &()| {
        let row = [button("a"), button("b").class("b")];
        let row = button_from(box_(Orientation::Horizontal, row)).class("line");
        row.halign(Align::Center).valign(Align::Center)
    };
    let steps = || {
        let at = |x| {
            ScriptStep::Event(InputEvent::PointerMotion {
                x,
                y: 60.0,
                time_ms: 0,
            })
        };
        let enter = ScriptStep::Event(InputEvent::PointerEnter {
            x: 85.0,
            y: 60.0,
            serial: 0,
            target: SurfaceTarget::Window,
        });
        let way = [0, 0, 100].map(|ms| ScriptStep::Advance(Duration::from_millis(ms)));
        let end = [ScriptStep::Later(Duration::from_millis(150)), at(110.0)];
        std::iter::once(enter).chain(way).chain(end).collect()
    };
    let [is, want] = last_frames((), [css; 2], |()| false, to, view, steps);
    assert!(is == want, "it is short of its end");
}

/// An image that comes late is on all that has it, on each surface, whichever of them finds it.
// Mutation check: have `Tree::paint` not ask for more once it has found one, or `draw` not heed one
// that another surface has found.
#[test]
fn an_image_that_comes_late_is_painted_on_each_surface() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("late.png");
    let css = format!(
        "window, popup {{ background-color: #fff; }}
         button {{ min-width: 40px; min-height: 40px; padding: 0; margin: 0 0 60px; border: none; }}
         button {{ background-image: url(\"{}\"); }} button:hover {{ background-color: #f00; }}",
        path.display()
    );
    let two = || {
        let two = [button("a"), button("b")];
        box_(Orientation::Vertical, two).halign(Align::Start)
    };
    let update = move |opens: &mut bool, open: bool| {
        if !open || std::mem::replace(opens, true) {
            return Cmd::None;
        }
        let anchor = crate::layout::Rect::new(0.0, 0.0, 10.0, 10.0);
        Cmd::OpenPopup {
            anchor: PopupAnchorPoint::Rect(anchor),
            positioner: Positioner::menu(anchor, (60, 200)),
            view: Rc::new(two),
        }
    };
    let mut app = App::new(false, update, move |_| two())
        .with_sheet(CompiledSheet::compile(&css))
        .with_fonts(FontDatabase::probe_only())
        .with_icons(IconTheme::with_name_and_roots("hicolor", Vec::new()));
    app.painting = Painting::Check;
    // It comes from beside them, so that no more than the first is painted.
    let enter = |target| {
        ScriptStep::Event(InputEvent::PointerEnter {
            x: 55.0,
            y: 20.0,
            serial: 0,
            target,
        })
    };
    let onto = || {
        ScriptStep::Event(InputEvent::PointerMotion {
            x: 20.0,
            y: 20.0,
            time_ms: 0,
        })
    };
    let rest = || (0..4).map(|_| ScriptStep::Advance(Duration::ZERO));
    let come = ScriptStep::Images(Box::new(move |images| {
        std::fs::write(&path, crate::paint::tests::RED_3X3_PNG).expect("write");
        images.expire_misses_for_test();
    }));
    let [window, popup] = [
        SurfaceTarget::Window,
        SurfaceTarget::Popup(PopupKey::from_raw(0)),
    ];
    let steps = std::iter::once(ScriptStep::Message(true)).chain(rest());
    let steps = steps.chain([enter(window)]).chain(rest());
    let steps = steps.chain([come, onto()]).chain(rest());
    let steps = steps.chain([enter(popup), onto()]).chain(rest()).collect();
    let shown = app.run_offscreen((200, 200), Rc::new(ManualClock::new()), steps);
    shown.expect("the offscreen loop runs");
}

/// What can be seen through is not painted on what was there.
// Mutation check: do not clear a part before it is painted.
#[test]
fn a_part_that_can_be_seen_through_is_cleared() {
    use Step::*;
    let css = "window { background-color: transparent; } .a { margin-top: 80px; }
               .a { background-color: rgba(0, 0, 0, .3); }
               .a:hover { background-color: rgba(255, 0, 0, .3); }";
    let steps = [To(9., 9.), To(150., 50.), To(9., 9.), To(150., 50.)];
    let percent = painted(css, two_buttons, &steps);
    assert!((101..300).contains(&percent), "{percent} %");
}

/// What is painted as a whole, moved or blurred can be anywhere.
// Mutation check: in `Tree::drawn`, leave out the effect of what a node is in, or the old one; in
// `paint_one`, pass over what is in a node with an effect.
#[test]
fn what_an_effect_has_moved_is_painted_where_it_is() {
    use Step::*;
    let steps = [
        To(9., 9.),
        To(150., 50.),
        To(9., 9.),
        To(150., 50.),
        To(9., 40.),
    ];
    let place = ".a { margin-top: 80px; }";
    for css in [
        ".page { transform: translate(90px, 70px); } .a:hover { background-color: #f00; }",
        ".page { transform: scale(.5); } .a:hover { background-color: #f00; }",
        ".a { transform: translate(-90px, 60px); } .a:hover { transform: none; }",
        ".a:hover { transform: translate(-90px, 60px); }",
        ".a { opacity: .5; } .a:hover { opacity: 1; }",
        ".page { filter: blur(3px); } .a:hover { background-color: #f00; }",
        ".line { transform: translate(100px, -90px); } .a:hover { background-color: #f00; }",
    ] {
        painted(&format!("{place} {css}"), two_buttons, &steps);
    }
}

/// A controller can draw past its box, on what is only seen through something else.
// Mutation check: have `paint_one` not ask it where, or not look at what is in a node that it
// passes over.
#[test]
fn what_draws_past_its_box_is_painted_there() {
    use Step::*;
    let css = ".far { min-width: 20px; min-height: 20px; } .b { margin-left: 180px; }
               .b { background-color: rgba(0, 0, 0, 0); }
               .b:hover { background-color: rgba(255, 0, 0, .3); }";
    let steps = [To(9., 9.), To(210., 150.), To(9., 9.), To(210., 150.)];
    let percent = painted(css, two_buttons, &steps);
    assert!((101..200).contains(&percent), "{percent} %");
    let percent = painted(css, a_long_text, &[To(9., 9.), To(210., 100.), To(9., 9.)]);
    assert!((101..200).contains(&percent), "{percent} %");
}

/// A row of a scroller is only drawn in there, but its bars and what is open over it are not.
// Mutation check: in `Tree::drawn`, clip the bars too, or go on past a layer.
#[test]
fn what_is_clipped_is_painted_where_it_shows() {
    use Step::*;
    let hover =
        ".a:hover { background-color: #f00; outline: 3px solid #00f; outline-offset: 9px; }";
    let rows = [
        To(9., 40.),
        Scroll(33.),
        To(20., 60.),
        To(20., 180.),
        To(20., 20.),
    ];
    painted(hover, many_rows, &rows);
    let slider = "@keyframes glow { from { outline-color: #fff; } to { outline-color: #0a0; } }
                  slider { outline: 3px solid #fff; outline-offset: 9px; }
                  slider { animation: glow 400ms linear 2; }";
    let steps = [
        To(9., 9.),
        Wait(90),
        Wait(90),
        Wait(90),
        Wait(90),
        Wait(500),
    ];
    painted(slider, many_rows, &steps);
    let list = "popover row:hover, popover .row:hover { background-color: #f00; }
                row { transition: background-color 100ms linear; }
                row:hover { background-color: #f00; }";
    let rows = [80., 105., 125., 145., 165., 185.].map(|y| To(150., y));
    let rows = rows
        .into_iter()
        .flat_map(|to| [to, Wait(40), Wait(40), Wait(40)]);
    let steps: Vec<Step> = [To(150., 80.), Click].into_iter().chain(rows).collect();
    painted(list, a_list, &steps);
}
