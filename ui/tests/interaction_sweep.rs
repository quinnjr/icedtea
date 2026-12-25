//! Every widget kind in a real window, with real pointer and key events: one
//! table with what each says to them, plain, in a scrolled and padded parent,
//! insensitive, and with items that go away.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use icedtea_ui::anim::ManualClock;
use icedtea_ui::css::cascade::CompiledSheet;
use icedtea_ui::gallery::{GalleryModel, GalleryMsg, Sample, Theme, own_kinds, sample};
use icedtea_ui::icons::IconTheme;
use icedtea_ui::layout::{Align, Rect};
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::app::ScriptStep;
use icedtea_ui::view::builders as w;
use icedtea_ui::view::{App, Cmd, EventKind, Handler, Kind, ListItem, View};
use icedtea_ui::widgets::Orientation;
use icedtea_ui::widgets::types::{ItemFactory, StackPageInfo};
use icedtea_ui::window::keyboard::{KeyEvent, Mods};
use icedtea_ui::window::layer::BTN_LEFT;
use icedtea_ui::window::pointer::{Scroll, ScrollSource, WHEEL_STEP};
use icedtea_ui::window::{InputEvent, SurfaceTarget};
use xkbcommon::xkb::{self, keysyms};

const SIZE: (u32, u32) = (400, 400);
/// How far the parent is scrolled, and its padding.
const SCROLLED: f32 = 40.0;
/// As little as gives everything a size: the theme has no part in what is said,
/// and takes most of the time.
const SHEET: &str = "
.padded { padding: 60px 30px; }
button, row, tab, item, modelbutton, entry, child, day-number, checkbutton { min-width: 20px; min-height: 20px; }
switch { min-width: 40px; min-height: 20px; }
slider { min-width: 12px; min-height: 12px; }
separator { min-height: 4px; }
trough { min-width: 12px; min-height: 12px; }
scale, scrollbar.horizontal { min-width: 100px; min-height: 16px; }
row:selected, tab:checked, child:selected { background-color: rgb(255, 0, 0); }
";
/// From a widget's part to where there is none.
const FAR: f64 = 150.0;

/// What the application is told to do, in the one kind of message there is.
const NEXT: &str = "!next";
const OFF: &str = "!off";
const ON: &str = "!on";
/// To be told so itself.
const MARK: &str = "!mark";

#[derive(Clone, Copy)]
struct Shown {
    sensitive: bool,
    items: Option<u64>,
}

/// A step of a script.
#[derive(Clone, Copy)]
enum Do {
    Key(u32),
    Move(f64, f64),
    /// The left button, down or up.
    Left(bool),
    RightClick,
    Wheel(f32),
    Tell(&'static str),
    Items(u64),
    /// What follows is said by the next step of the table.
    Next,
}

fn own(kind: Kind) -> View<GalleryMsg> {
    match sample(kind, &GalleryModel::new(Theme::Light, Some(kind))) {
        Sample::Own(view) => view,
        Sample::Within(other) => panic!("{kind:?} is in {other:?}"),
    }
}

/// `view`, telling whatever happens to it.
fn telling(kind: Kind, mut view: View<GalleryMsg>) -> View<GalleryMsg> {
    for event in EventKind::ALL.iter().copied() {
        let say = move |of: String| {
            let what = format!("{event:?} {of}");
            GalleryMsg::Changed(kind, what.trim_end().to_owned())
        };
        let handler = match event {
            EventKind::Click | EventKind::Close => Handler::Unit(say(String::new())),
            EventKind::Activate
                if matches!(kind, Kind::Entry | Kind::SearchEntry | Kind::PasswordEntry) =>
            {
                Handler::Unit(say(String::new()))
            }
            EventKind::Activate
            | EventKind::Selected
            | EventKind::PageChanged
            | EventKind::Response => Handler::Index(Rc::new(move |i| say(i.to_string()))),
            EventKind::ValueChanged => Handler::Float(Rc::new(move |x| say(format!("{x:.2}")))),
            EventKind::Toggle | EventKind::Expanded => {
                Handler::Bool(Rc::new(move |on| say(on.to_string())))
            }
            EventKind::Change
            | EventKind::ActivateLink
            | EventKind::DateSelected
            | EventKind::Search => Handler::Text(Rc::new(move |text| say(text.to_owned()))),
            _ => continue,
        };
        view = view.on(event, handler);
    }
    view
}

fn items(count: u64) -> Rc<[ListItem]> {
    (0..count)
        .map(|id| ListItem::new(id, &format!("Row {id}")))
        .collect()
}

/// The kinds that show what is in a list, with `count` in it.
fn listing(kind: Kind, count: u64) -> Option<View<GalleryMsg>> {
    let rows = ItemFactory::label_only;
    let names = || (0..count).map(|id| format!("Row {id}"));
    let page = |title: String| StackPageInfo {
        name: Rc::from(&*title),
        title: Rc::from(title),
        icon: None,
        needs_attention: false,
    };
    let sized = |view: View<GalleryMsg>| view.width_request(200).height_request(120);
    Some(match kind {
        Kind::DropDown => w::drop_down_from(items(count)),
        Kind::ListView => sized(w::list_view(items(count), rows())),
        Kind::GridView => sized(w::grid_view(items(count), rows())),
        Kind::ColumnView => {
            let columns = [w::column_view_column("Name", rows())];
            sized(w::column_view(items(count), columns))
        }
        Kind::ListBox => w::list_box(names().map(|name| w::list_box_row(w::label(&name)))),
        Kind::FlowBox => w::flow_box(names().map(|name| w::label(&name))),
        Kind::Notebook => w::notebook(names().map(|name| w::notebook_tab(&name, w::label(&name)))),
        Kind::StackSwitcher => w::stack_switcher(names().map(page).collect()),
        Kind::StackSidebar => w::stack_sidebar(names().map(page).collect()),
        Kind::PopoverMenu => {
            let items: Vec<View<GalleryMsg>> = names().map(|n| w::popover_menu_item(&n)).collect();
            w::PopoverExt::autohide(w::popover_menu(items), false)
        }
        _ => return None,
    })
}

/// The widget and a button after it, in what is around them.
fn page(kind: Kind, shown: Shown, scrolled: bool) -> View<GalleryMsg> {
    let view = match shown.items {
        Some(count) => listing(kind, count).expect("a list"),
        None => own(kind),
    };
    let view = telling(kind, view)
        .sensitive(shown.sensitive)
        .halign(Align::Start)
        .valign(Align::Start)
        .id("it")
        .key("it");
    let other = w::button("Other")
        .on_click(GalleryMsg::Changed(Kind::Button, "other".to_owned()))
        .key("other");
    if !scrolled {
        // The rest of the window below, for what is above to stay where it is.
        let room = w::label("").vexpand(true).key("room");
        return w::box_(Orientation::Vertical, [view, other, room]).vexpand(true);
    }
    let room = w::label("").height_request(600).key("room");
    let all = w::box_(Orientation::Vertical, [view, other, room]);
    w::scrolled_window(all.class("padded"))
        .width_request(SIZE.0 as i32)
        .height_request(SIZE.1 as i32)
}

fn sheet() -> CompiledSheet {
    thread_local! {
        static DONE: CompiledSheet = CompiledSheet::compile(SHEET);
    }
    DONE.with(Clone::clone)
}

fn app(kind: Kind, shown: Shown, scrolled: bool) -> (App<Shown, GalleryMsg>, Told) {
    let told = Told::default();
    told.borrow_mut().push(Vec::new());
    let log = Rc::clone(&told);
    let update = move |model: &mut Shown, msg: GalleryMsg| {
        match msg {
            GalleryMsg::Search(what) => match (what.as_str(), what.strip_prefix("!items ")) {
                (NEXT, _) => log.borrow_mut().push(Vec::new()),
                (OFF, _) => model.sensitive = false,
                (ON, _) => model.sensitive = true,
                (MARK, _) => log.borrow_mut().last_mut().unwrap().push(what),
                (_, Some(count)) => model.items = count.parse().ok(),
                _ => panic!("{what}"),
            },
            GalleryMsg::Changed(Kind::FontDialog, _) => {
                log.borrow_mut()
                    .last_mut()
                    .unwrap()
                    .push("Change".to_owned());
            }
            GalleryMsg::Changed(_, what) => log.borrow_mut().last_mut().unwrap().push(what),
            other => log
                .borrow_mut()
                .last_mut()
                .unwrap()
                .push(format!("{other:?}")),
        }
        Cmd::None
    };
    let app = App::new(shown, update, move |model| page(kind, *model, scrolled));
    (app, told)
}

type Told = Rc<RefCell<Vec<Vec<String>>>>;

/// Where the widget's `at`-th part with CSS name `name` is.
fn part(kind: Kind, shown: Shown, scrolled: bool, (name, at): (&str, usize)) -> Rect {
    let probe = app(kind, shown, scrolled)
        .0
        .probe(
            SIZE,
            sheet(),
            FontDatabase::new(),
            IconTheme::with_name_and_roots("hicolor", vec![]),
            Rc::new(ManualClock::new()),
        )
        .expect("a layout");
    let it = probe
        .root()
        .descendants()
        .find(|node| node.id().is_some_and(|id| id.as_str() == "it"))
        .expect("the widget");
    let node = std::iter::once(it.clone())
        .chain(it.descendants())
        .filter(|node| &*node.name() == name)
        .nth(at)
        .unwrap_or_else(|| panic!("no {name} {at} in a {kind:?}"));
    probe.allocation(&node).expect("a place").border_box
}

/// What the application is told in each step of `script`.
fn play(kind: Kind, shown: Shown, scrolled: bool, script: &[Do]) -> Vec<String> {
    let settle = || (0..3).map(|_| ScriptStep::Advance(Duration::from_millis(300)));
    let event = ScriptStep::Event;
    let mut steps = vec![event(InputEvent::KeyboardEnter {
        serial: 1,
        target: SurfaceTarget::Window,
    })];
    steps.extend(settle());
    let wheel = |dy| {
        event(InputEvent::Scroll(Scroll {
            dx: 0.0,
            dy,
            source: ScrollSource::Wheel,
            stop: false,
            time_ms: 0,
        }))
    };
    let to = |(x, y): (f64, f64)| {
        event(InputEvent::PointerEnter {
            x,
            y,
            serial: 3,
            target: SurfaceTarget::Window,
        })
    };
    let press = |button, pressed| {
        event(InputEvent::PointerButton {
            button,
            pressed,
            serial: 4,
            time_ms: 0,
        })
    };
    if scrolled {
        steps.extend([to((5.0, 5.0)), wheel(SCROLLED)]);
        steps.extend(settle());
    }
    for act in script {
        match *act {
            Do::Key(sym) => steps.extend([true, false].map(|pressed| {
                let keysym = xkb::Keysym::from(sym);
                let written = Some(xkb::keysym_to_utf8(keysym));
                event(InputEvent::Key(KeyEvent {
                    keycode: 0,
                    keysym,
                    base: keysym,
                    utf8: written.map(|text| text.trim_end_matches('\0').to_owned()),
                    mods: Mods::empty(),
                    consumed: Mods::empty(),
                    pressed,
                    repeat: false,
                    serial: 2,
                    time_ms: 0,
                }))
            })),
            Do::Move(x, y) => steps.push(to((x, y))),
            Do::Left(pressed) => steps.push(press(BTN_LEFT, pressed)),
            Do::RightClick => steps.extend([true, false].map(|on| press(BTN_LEFT + 1, on))),
            Do::Wheel(dy) => steps.push(wheel(dy)),
            Do::Tell(what) => steps.push(ScriptStep::Message(GalleryMsg::Search(what.to_owned()))),
            Do::Items(count) => {
                let what = format!("!items {count}");
                steps.push(ScriptStep::Message(GalleryMsg::Search(what)));
            }
            Do::Next => {
                steps.extend(settle());
                let next = GalleryMsg::Search(NEXT.to_owned());
                steps.push(ScriptStep::Message(next));
                continue;
            }
        }
        steps.push(ScriptStep::Advance(Duration::from_millis(30)));
    }
    let (app, told) = app(kind, shown, scrolled);
    app.with_sheet(sheet())
        .with_fonts(FontDatabase::new())
        .with_icons(IconTheme::with_name_and_roots("hicolor", vec![]))
        .run_offscreen(SIZE, Rc::new(ManualClock::new()), steps)
        .expect("offscreen run");
    let told = told.borrow();
    told.iter().map(|said| said.join(", ")).collect()
}

const KEYS: [u32; 10] = [
    keysyms::KEY_Down,
    keysyms::KEY_Up,
    keysyms::KEY_Right,
    keysyms::KEY_Left,
    keysyms::KEY_Home,
    keysyms::KEY_End,
    keysyms::KEY_Return,
    keysyms::KEY_space,
    keysyms::KEY_Escape,
    keysyms::KEY_a,
];
const TAB: Do = Do::Key(keysyms::KEY_Tab);

const PLAIN: Shown = Shown {
    sensitive: true,
    items: None,
};

/// What a kind says.
struct Row {
    kind: Kind,
    /// Where the pointer goes: the centre of the n-th part with this CSS name.
    at: (&'static str, usize),
    /// To a right click, a press let go elsewhere, a click, the wheel.
    pointer: [&'static str; 4],
    /// To each of [`KEYS`], one Tab after the window has the keyboard.
    keys: [&'static str; 10],
    /// How many more Tabs it takes to be at what is after the widget.
    stops: usize,
    /// How far across that part it is, for one with parts of its own.
    across: f32,
}

/// To every key, for what the keyboard passes over: it is at the other button.
const PASSED: [&str; 10] = ["", "", "", "", "", "", "other", "other", "", ""];
const NOTHING: [&str; 4] = [""; 4];

/// One that has nothing to say, or only to do with what is in it.
fn quiet(kind: Kind) -> Row {
    Row {
        kind,
        at: (kind.css_name(), 0),
        pointer: NOTHING,
        keys: PASSED,
        stops: 0,
        across: 0.5,
    }
}

fn row(kind: Kind, pointer: [&'static str; 4], keys: [&'static str; 10]) -> Row {
    Row {
        pointer,
        keys,
        stops: 1,
        ..quiet(kind)
    }
}

fn at(name: &'static str, nth: usize, row: Row) -> Row {
    Row {
        at: (name, nth),
        ..row
    }
}

/// Only Return and Space do anything, and only a click.
fn pressed(kind: Kind, click: &'static str, enter: &'static str, space: &'static str) -> Row {
    let keys = ["", "", "", "", "", "", enter, space, "", ""];
    row(kind, ["", "", click, ""], keys)
}

fn table() -> Vec<Row> {
    let mut all: Vec<Row> = [
        Kind::Label,
        Kind::Spinner,
        Kind::Statusbar,
        Kind::LevelBar,
        Kind::ProgressBar,
        Kind::InfoBar,
        Kind::Image,
        Kind::Picture,
        Kind::Separator,
        Kind::WindowControls,
        Kind::Popover,
        Kind::Box,
        Kind::Grid,
        Kind::CenterBox,
        Kind::ScrolledWindow,
        Kind::Frame,
        Kind::Overlay,
        Kind::Stack,
        Kind::Window,
        Kind::ShortcutsWindow,
        Kind::AboutDialog,
    ]
    .map(quiet)
    .into();
    all.extend([
        at(
            "scrollbar",
            0,
            Row {
                pointer: [
                    "",
                    "ValueChanged 0.30, ValueChanged 0.75",
                    "ValueChanged 0.38",
                    "",
                ],
                ..quiet(Kind::Scrollbar)
            },
        ),
        row(
            Kind::TextView,
            NOTHING,
            [
                "",
                "",
                "",
                "",
                "",
                "",
                "Change Text view",
                "Change Text view",
                "",
                "Change Text view\n a",
            ],
        ),
        row(
            Kind::Scale,
            [
                "",
                "ValueChanged 50.00, ValueChanged 100.00",
                "ValueChanged 50.00",
                "",
            ],
            [
                "ValueChanged 39.00",
                "ValueChanged 40.00",
                "ValueChanged 41.00",
                "ValueChanged 40.00",
                "ValueChanged 0.00",
                "ValueChanged 100.00",
                "",
                "",
                "",
                "",
            ],
        ),
        Row {
            pointer: [
                "motion 32 24 0, down 32 24 273, up 32 24 273",
                "down 32 24 272, motion 182 174 0, up 182 174 272",
                "motion 32 24 0, down 32 24 272, up 32 24 272",
                "",
            ],
            ..quiet(Kind::DrawingArea)
        },
        pressed(
            Kind::Calendar,
            "DateSelected 2026-08-13",
            "DateSelected 2026-08-27",
            "DateSelected 2026-08-27",
        ),
        pressed(Kind::Button, "Click", "Click", "Click"),
        pressed(
            Kind::ToggleButton,
            "Toggle true",
            "Toggle true",
            "Toggle false",
        ),
        pressed(
            Kind::LinkButton,
            "ActivateLink https://example.invalid/",
            "ActivateLink https://example.invalid/",
            "ActivateLink https://example.invalid/",
        ),
        pressed(
            Kind::CheckButton,
            "Toggle true",
            "Toggle true",
            "Toggle false",
        ),
        // They open and shut something.
        pressed(Kind::MenuButton, "", "", ""),
        pressed(Kind::DropDown, "", "", "Selected 0"),
        // The second is one that was slid on before.
        row(
            Kind::Switch,
            ["", "Toggle true", "Toggle false", ""],
            [
                "",
                "",
                "",
                "",
                "",
                "",
                "Toggle true",
                "Toggle false",
                "",
                "",
            ],
        ),
        pressed(Kind::ColorDialogButton, "Click", "Click", "Click"),
        pressed(
            Kind::ColorDialog,
            "ValueChanged 4292877092.00",
            "ValueChanged 4288266737.00",
            "ValueChanged 4288266737.00",
        ),
        pressed(Kind::FontDialogButton, "Click", "Click", "Click"),
        // Which fonts there are is up to the system.
        row(
            Kind::FontDialog,
            ["", "Change", "", ""],
            ["Change", "Change", "", "", "", "", "", "", "", ""],
        ),
        row(
            Kind::Entry,
            NOTHING,
            [
                "",
                "",
                "",
                "",
                "",
                "",
                "Activate",
                "Change Entry",
                "",
                "Change Entry a",
            ],
        ),
        row(
            Kind::SearchEntry,
            NOTHING,
            [
                "",
                "",
                "",
                "",
                "",
                "",
                "Activate",
                "Change, Search",
                "",
                "Change  a, Search  a",
            ],
        ),
        row(
            Kind::PasswordEntry,
            NOTHING,
            [
                "",
                "",
                "",
                "",
                "",
                "",
                "Activate",
                "Change hunter2",
                "",
                "Change hunter2 a",
            ],
        ),
        Row {
            across: 0.8,
            ..row(
                Kind::SpinButton,
                [
                    "",
                    "ValueChanged 4.00",
                    "ValueChanged 5.00",
                    "ValueChanged 4.00",
                ],
                [
                    "ValueChanged 2.00",
                    "ValueChanged 3.00",
                    "",
                    "",
                    "",
                    "",
                    "",
                    "",
                    "",
                    "",
                ],
            )
        },
        row(Kind::EditableLabel, NOTHING, [""; 10]),
        row(
            Kind::Paned,
            NOTHING,
            [
                "ValueChanged 91.00",
                "ValueChanged 90.00",
                "ValueChanged 91.00",
                "ValueChanged 90.00",
                "ValueChanged 0.00",
                "ValueChanged 200.00",
                "",
                "",
                "",
                "",
            ],
        ),
        pressed(
            Kind::Expander,
            "Expanded true",
            "Expanded true",
            "Expanded false",
        ),
        row(
            Kind::SearchBar,
            NOTHING,
            ["", "", "", "", "", "", "", "", "Toggle false", ""],
        ),
        Row {
            stops: 2,
            ..pressed(
                Kind::ActionBar,
                "",
                "Clicked(ActionBar)",
                "Clicked(ActionBar)",
            )
        },
        pressed(
            Kind::HeaderBar,
            "",
            "Clicked(HeaderBar)",
            "Clicked(HeaderBar)",
        ),
        at(
            "tab",
            1,
            row(
                Kind::Notebook,
                ["", "PageChanged 1", "", ""],
                [
                    "",
                    "",
                    "PageChanged 1",
                    "PageChanged 0",
                    "",
                    "",
                    "",
                    "",
                    "",
                    "",
                ],
            ),
        ),
        at(
            "button",
            1,
            row(
                Kind::StackSwitcher,
                ["", "", "Selected 1", ""],
                ["", "", "Selected 1", "Selected 0", "", "", "", "", "", ""],
            ),
        ),
        at(
            "row",
            1,
            row(
                Kind::StackSidebar,
                ["", "Selected 1", "Activate 1", ""],
                [
                    "Selected 1",
                    "Selected 0",
                    "",
                    "",
                    "",
                    "Selected 1",
                    "Activate 1",
                    "Activate 1",
                    "",
                    "",
                ],
            ),
        ),
        at(
            "row",
            1,
            row(
                Kind::ListBox,
                ["", "Selected 1", "Activate 1", ""],
                [
                    "Selected 1",
                    "Selected 0",
                    "",
                    "",
                    "",
                    "Selected 2",
                    "Activate 2",
                    "Activate 2",
                    "",
                    "",
                ],
            ),
        ),
        at(
            "flowboxchild",
            1,
            row(
                Kind::FlowBox,
                ["", "", "Selected 1", ""],
                [
                    "Selected 3",
                    "Selected 0",
                    "Selected 1",
                    "Selected 0",
                    "",
                    "Selected 5",
                    "Activate 5",
                    "Activate 5",
                    "",
                    "",
                ],
            ),
        ),
        at(
            "row",
            1,
            row(
                Kind::ListView,
                ["", "", "Selected 1", ""],
                ["", "", "", "", "", "Selected 9", "Activate 9", "", "", ""],
            ),
        ),
        at(
            "child",
            1,
            row(
                Kind::GridView,
                ["", "", "Selected 1", ""],
                [
                    "Selected 0",
                    "",
                    "Selected 1",
                    "Selected 0",
                    "",
                    "Selected 9",
                    "Activate 9",
                    "",
                    "",
                    "",
                ],
            ),
        ),
        Row {
            stops: 2,
            ..at(
                "row",
                1,
                row(
                    Kind::ColumnView,
                    ["", "", "Selected 1", ""],
                    [
                        "Selected 0",
                        "",
                        "",
                        "",
                        "",
                        "Selected 9",
                        "Activate 9",
                        "",
                        "",
                        "",
                    ],
                ),
            )
        },
        pressed(Kind::PopoverMenu, "Activate 1", "Activate 0", "Activate 0"),
        at(
            "item",
            0,
            pressed(Kind::PopoverMenuBar, "", "Activate 0", ""),
        ),
        pressed(Kind::AlertDialog, "", "Response 0", "Response 0"),
    ]);
    all
}

fn spot(of: Rect, across: f32, up: f32) -> (f64, f64) {
    let (x, y) = (of.x + of.width * across, of.y + of.height / 2.0 - up);
    (f64::from(x.floor()), f64::from(y.floor()))
}

/// The four things the pointer does at `at`, the last of them a notch of the wheel. A
/// scroll by nothing is part of that: the end of a gesture on a touchpad is one.
fn pointer((x, y): (f64, f64)) -> Vec<Do> {
    let there = Do::Move(x, y);
    let mut all = vec![there, Do::RightClick, Do::Next];
    all.extend([Do::Left(true), Do::Move(x + FAR, y + FAR), Do::Left(false)]);
    all.extend([Do::Next, there, Do::Left(true), Do::Left(false)]);
    all.extend([Do::Next, Do::Wheel(0.0), Do::Wheel(WHEEL_STEP)]);
    all
}

/// Tab to it, every key, then Tab on and Space.
fn keys(stops: usize) -> Vec<Do> {
    let mut all = vec![TAB];
    all.extend(KEYS.iter().flat_map(|&key| [Do::Next, Do::Key(key)]));
    all.push(Do::Next);
    all.extend(std::iter::repeat_n(TAB, stops));
    all.push(Do::Key(keysyms::KEY_space));
    all
}

/// A press, let go of where nothing comes of it, or once the widget has been
/// disabled; and a click after that.
fn pressed_before((x, y): (f64, f64), disabled: bool) -> Vec<Do> {
    let there = Do::Move(x, y);
    let mut all = vec![there, Do::Left(true)];
    if disabled {
        all.extend([Do::Tell(OFF), Do::Next, Do::Left(false), Do::Next]);
        all.extend([Do::Tell(ON), Do::Next]);
    } else {
        // To the left, which a switch that is off does not mind.
        all.extend([Do::Move(x - FAR, y), Do::Left(false), Do::Next]);
    }
    all.extend([there, Do::Left(true), Do::Left(false)]);
    all
}

/// The kinds that show a list, with what opens it and what goes on in it, or to
/// its end.
const LISTS: [(Kind, &[u32], u32); 10] = [
    (Kind::DropDown, &[keysyms::KEY_Return], keysyms::KEY_End),
    (Kind::ListView, &[], keysyms::KEY_End),
    (Kind::GridView, &[], keysyms::KEY_End),
    (Kind::ColumnView, &[], keysyms::KEY_End),
    (Kind::ListBox, &[], keysyms::KEY_End),
    (Kind::FlowBox, &[], keysyms::KEY_End),
    (Kind::StackSidebar, &[], keysyms::KEY_End),
    (Kind::PopoverMenu, &[], keysyms::KEY_Down),
    (Kind::Notebook, &[], keysyms::KEY_Right),
    (Kind::StackSwitcher, &[], keysyms::KEY_Right),
];

/// The last number in what was said.
fn number(said: &str) -> Option<usize> {
    said.split([' ', ',']).rev().find_map(|n| n.parse().ok())
}

/// More than fit, gone to the end of; fewer; none; a few again.
fn check_list(row: &Row, open: &[u32], on: u32, wrong: &mut Vec<String>) {
    let kind = row.kind;
    let of = |count| Shown {
        sensitive: true,
        items: Some(count),
    };
    // Their items have the focus, not they.
    let is_of_stops = matches!(kind, Kind::ListBox | Kind::FlowBox);
    let to_end = |count: usize| {
        // Shut what is open, and be in the list where it had no item before. Where the one that
        // had the focus went, another has it.
        let mut all = vec![Do::Key(keysyms::KEY_Escape)];
        if is_of_stops && matches!(count, 20 | 3) {
            all.push(TAB);
        }
        all.extend(open.iter().map(|&key| Do::Key(key)));
        if on == keysyms::KEY_End {
            all.push(Do::Key(on));
        } else {
            let back = [keysyms::KEY_Left, keysyms::KEY_Up][usize::from(on == keysyms::KEY_Down)];
            all.push(Do::Key(back));
            all.extend(std::iter::repeat_n(Do::Key(on), count));
        }
        all.push(Do::Key(keysyms::KEY_Return));
        all
    };
    let mut script = Vec::new();
    if !is_of_stops {
        script.push(TAB);
    }
    script.extend(to_end(20));
    for count in [5, 0, 3] {
        script.extend([Do::Next, Do::Items(count), Do::Next]);
        if on == keysyms::KEY_End && open.is_empty() {
            // The one it was at is gone.
            script.push(Do::Key(keysyms::KEY_Return));
            script.push(Do::Tell(MARK));
        }
        script.extend(to_end(count as usize));
    }
    let said = play(kind, of(20), false, &script);
    let gone = |(at, count): (usize, usize)| {
        let first = said[at].split_once(MARK).map(|(first, _)| first);
        first.and_then(number).is_some_and(|n| n >= count)
    };
    if [(2, 5), (4, 0), (6, 3)].into_iter().any(gone) {
        wrong.push(format!("{kind:?}, one that is gone: {said:?}"));
    }
    let said: Vec<_> = said
        .iter()
        .map(|said| said.split_once(MARK).map_or(&**said, |(_, last)| last))
        .collect();
    let last = |at: usize, count: usize| {
        let last = number(said[at]);
        // A menu goes round.
        last == Some(count - 1) || kind == Kind::PopoverMenu && last.is_some_and(|n| n < count)
    };
    // Nor does an emptied menu forget where it was, which no application has.
    let silent = |&at: &usize| match (at, kind) {
        (4, Kind::PopoverMenu) => true,
        // The focus is on what is beside the empty list.
        (4, _) if is_of_stops => said[at].contains("other"),
        _ => said[at].is_empty(),
    };
    let silent = [1, 3, 4, 5].iter().all(silent);
    if !(last(0, 20) && last(2, 5) && last(6, 3) && silent) {
        wrong.push(format!("{kind:?} with 20, 5, 0 and 3: {said:?}"));
    }
    if kind == Kind::DropDown {
        // Its list is not there until it is open: see `keyboard.rs`.
        return;
    }
    let (x, y) = spot(part(kind, of(5), false, row.at), row.across, 0.0);
    let there = Do::Move(x, y);
    let mut script = vec![there, Do::Wheel(2000.0), Do::Next, Do::Items(5), Do::Next];
    script.extend([there, Do::Left(true), Do::Left(false)]);
    let said = play(kind, of(20), false, &script);
    if number(&said[2]).is_none_or(|n| n >= 5) {
        wrong.push(format!(
            "{kind:?}, scrolled, then with 5, clicked: {said:?}"
        ));
    }
}

/// Mutation check: have `ColumnViewC` leave out `captures`, or shift nothing.
#[test]
fn a_column_header_sorts_and_its_edge_does_not() {
    let kind = Kind::ColumnView;
    for scrolled in [false, true] {
        let up = if scrolled { SCROLLED } else { 0.0 };
        let header = |at| part(kind, PLAIN, scrolled, ("button", at));
        let (first, second) = (spot(header(0), 0.5, up), spot(header(1), 0.0, up));
        let click = |x: f64| {
            [
                Do::Move(x, first.1),
                Do::Left(true),
                Do::Left(false),
                Do::Next,
            ]
        };
        let there = second.0 + 10.0;
        let (edge, wider) = (second.0 - 1.0, second.0 + 60.0);
        let mut script = [click(first.0), click(first.0), click(there)].concat();
        script.extend([Do::Move(edge, first.1), Do::Left(true)]);
        script.extend([Do::Move(wider, first.1), Do::Left(false), Do::Next]);
        script.extend(click(there));
        let sorted = [
            "0:ascending",
            "0:descending",
            "1:ascending",
            "",
            "1:descending",
        ];
        let sorted = sorted.map(|how| match how {
            "" => String::new(),
            how => format!("Change {how}"),
        });
        let said = play(kind, PLAIN, scrolled, &script);
        assert_eq!(said[..5], sorted, "scrolled: {scrolled}");
    }
}

/// Mutation check: have `DropDownC` give its scroller nothing, or its rows what
/// is outside the list.
#[test]
fn a_long_drop_down_scrolls_with_the_wheel_and_ends_where_it_ends() {
    let kind = Kind::DropDown;
    let many = Shown {
        items: Some(40),
        ..PLAIN
    };
    let (x, y) = spot(part(kind, many, false, ("dropdown", 0)), 0.5, 0.0);
    let click = |down: f64| {
        [
            Do::Move(x, y + down),
            Do::Left(true),
            Do::Left(false),
            Do::Next,
        ]
    };
    let wheel = [Do::Move(x, y + 100.0), Do::Wheel(400.0), Do::Next];
    let near = play(
        kind,
        many,
        false,
        &[&click(0.0)[..], &click(100.0)].concat(),
    );
    let far = play(
        kind,
        many,
        false,
        &[&click(0.0)[..], &wheel, &click(100.0)].concat(),
    );
    let below = play(
        kind,
        many,
        false,
        &[&click(0.0)[..], &click(270.0)].concat(),
    );
    let (near, far) = (number(&near[1]), number(&far[2]));
    assert_eq!(
        far.zip(near).map(|(far, near)| far - near),
        Some(20),
        "{near:?} {far:?}"
    );
    assert_eq!(below[1], "", "rows go on below the list, unseen");
}

/// Mutation check: have `ExpanderC` ask only where the button was let go of.
#[test]
fn a_press_in_an_expander_let_go_of_on_its_title_is_no_click() {
    let kind = Kind::Expander;
    let (x, y) = spot(part(kind, PLAIN, false, ("title", 0)), 0.5, 0.0);
    let title = Do::Move(x, y);
    let content = Do::Move(x, y + 16.0);
    let mut script = vec![title, Do::Left(true), Do::Left(false), Do::Next];
    script.extend([content, Do::Left(true), title, Do::Left(false)]);
    assert_eq!(play(kind, PLAIN, false, &script), ["Expanded true", ""]);
}

/// Mutation check: take a row out, or anything of what a widget does.
#[test]
fn every_widget_does_with_real_input_what_the_table_says() {
    let kinds = own_kinds();
    for &kind in &kinds {
        let is_listed = LISTS.iter().any(|(listed, ..)| *listed == kind);
        assert_eq!(listing(kind, 1).is_some(), is_listed, "{kind:?}");
    }
    // Each has its own window, and most of the time goes into making those.
    let at = std::sync::atomic::AtomicUsize::new(0);
    let some = || {
        let mut wrong = Vec::new();
        while let Some(&kind) = kinds.get(at.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
            match table().iter().find(|row| row.kind == kind) {
                Some(row) => check_kind(row, &mut wrong),
                None => wrong.push(format!("{kind:?} has no row")),
            }
        }
        wrong
    };
    let wrong: Vec<String> = std::thread::scope(|scope| {
        let all: Vec<_> = (0..8).map(|_| scope.spawn(some)).collect();
        let all = all
            .into_iter()
            .flat_map(|one| one.join().expect("no panic"));
        all.collect()
    });
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

fn check_kind(row: &Row, wrong: &mut Vec<String>) {
    let kind = row.kind;
    let mut check = |what: &str, said: Vec<String>, expected: Vec<&str>| {
        if said != expected {
            wrong.push(format!("{kind:?} {what}\n   {said:?}\nnot {expected:?}"));
        }
    };
    let to_keys = |of: [&'static str; 10]| {
        let mut all = vec![""];
        all.extend(of);
        all.push("other");
        all
    };
    let off = Shown {
        sensitive: false,
        ..PLAIN
    };
    let there = spot(part(kind, PLAIN, false, row.at), row.across, 0.0);
    let inside = spot(part(kind, PLAIN, true, row.at), row.across, SCROLLED);
    for (scrolled, at) in [(false, there), (true, inside)] {
        let of = |what: &str| format!("{what}{}", if scrolled { ", scrolled" } else { "" });
        let said = play(kind, PLAIN, scrolled, &pointer(at));
        check(&of("pointer"), said, row.pointer.into());
        let said = play(kind, PLAIN, scrolled, &keys(row.stops));
        check(&of("keys"), said, to_keys(row.keys));
        let said = play(kind, off, scrolled, &pointer(at));
        check(&of("disabled, pointer"), said, NOTHING.into());
    }
    let said = play(kind, off, false, &keys(0));
    check("disabled, keys", said, to_keys(PASSED));
    let said = play(kind, PLAIN, false, &pressed_before(there, true));
    let click = play(kind, PLAIN, false, &pressed_before(there, false)).pop();
    let click = match kind {
        // It is at that value still.
        Kind::Scale | Kind::Scrollbar => "",
        _ => click.as_deref().expect("the click"),
    };
    let expected = vec![&*said[0], "", "", click];
    check("disabled while pressed", said.clone(), expected);
    if row.stops > 0 {
        let mut script = vec![TAB, Do::Tell(OFF), Do::Next];
        script.extend(KEYS.map(Do::Key));
        let said = play(kind, PLAIN, false, &script);
        check("disabled with the focus", said, vec!["", ""]);
    }
    if let Some((_, open, on)) = LISTS.iter().find(|(listed, ..)| *listed == kind) {
        check_list(row, open, *on, wrong);
    }
}
