//! The list of a drop-down is over the page: where it is, what is below it, and what closes it,
//! by the input that a window gets.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use icedtea_ui::anim::ManualClock;
use icedtea_ui::css::cascade::CompiledSheet;
use icedtea_ui::icons::{IconEnv, IconTheme};
use icedtea_ui::layout::Align;
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::app::{App, Frames, ScriptStep};
use icedtea_ui::view::builders::{self as w, BoxExt, DropDownExt};
use icedtea_ui::view::{Cmd, View};
use icedtea_ui::widgets::types::Orientation;
use icedtea_ui::window::keyboard::{KeyEvent, Mods};
use icedtea_ui::window::pointer::{Scroll, ScrollSource};
use icedtea_ui::window::{InputEvent, SurfaceTarget};
use xkbcommon::xkb::{self, keysyms};

const LEFT: u32 = 0x110;
const RIGHT: u32 = 0x111;

/// No text is drawn but on the button, so that a colour is of one thing only.
const SHEET: &str = "
    button { min-height: 20px; min-width: 60px; padding: 0; background-color: rgb(0, 255, 0); }
    dropdown > button { background-color: rgb(255, 255, 255); }
    popover { margin-top: 6px; }
    contents { background-color: rgb(0, 0, 255); border: 1px solid rgb(0, 0, 255); }
    row { min-height: 20px; color: transparent; }
    row:checked { background-color: rgb(255, 255, 0); }
    row:selected { background-color: rgb(255, 0, 0); }";

#[derive(Clone, Copy)]
struct Page {
    size: (u32, u32),
    /// How much is above the drop-down, and left of it.
    before: (i32, i32),
    after: i32,
    items: usize,
    /// Of each of their names.
    chars: usize,
    selected: usize,
    /// What the application selects in place of what is chosen.
    instead: Option<usize>,
    is_on: bool,
    is_there: bool,
}

const PAGE: Page = Page {
    size: (300, 260),
    before: (30, 10),
    after: 900,
    items: 3,
    chars: 3,
    selected: 0,
    instead: None,
    is_on: true,
    is_there: true,
};

#[derive(Clone, Debug)]
enum Msg {
    Chosen(usize),
    Clicked,
    LetGo,
    Items(usize),
    Off,
    Gone,
}

#[derive(Clone)]
enum Do {
    Press(f32, f32, u32),
    Wheel(f32, f32),
    Key(u32),
    /// The pointer goes there.
    Move(f32, f32),
    /// The user goes to another window.
    Leave,
    /// And comes back.
    Enter,
    Tell(Msg),
}
use Do::{Enter, Key, Leave, Move, Press, Tell, Wheel};

type Box4 = (f32, f32, f32, f32);

struct Seen {
    /// What there is with an id, at the end.
    at: HashMap<String, Box4>,
    told: Vec<String>,
    frames: Frames,
}

impl Seen {
    fn at(&self, id: &str) -> Box4 {
        *self.at.get(id).unwrap_or_else(|| panic!("no {id}"))
    }

    fn list(&self) -> Option<Box4> {
        self.at.get("it_list").copied()
    }

    fn color(&self, x: f32, y: f32) -> (u8, u8, u8) {
        let last = self.frames.len() - 1;
        let at = self.frames.pixel(last, x as u32, y as u32);
        let (r, g, b, _) = at.expect("in the window");
        (r, g, b)
    }
}

/// A page that scrolls: the drop-down, and right below that a button.
fn view(m: &Page) -> View<Msg> {
    let names: Vec<String> = (0..m.items)
        .map(|i| format!("{i}").repeat(m.chars))
        .collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut all = vec![w::label("").height_request(m.before.0)];
    if m.is_there {
        let list = w::drop_down(&names)
            .selected(m.selected)
            .on_selected(Msg::Chosen)
            .sensitive(m.is_on)
            .id("it");
        let left = w::label("").width_request(m.before.1);
        let row = w::box_(Orientation::Horizontal, [left, list]);
        all.push(row.halign(Align::Start));
    }
    all.push(w::button("").on_click(Msg::Clicked).id("next"));
    let rest = w::label("").height_request(m.after);
    all.push(rest.on_pointer_up(|_, _| Msg::LetGo));
    let page = w::box_(Orientation::Vertical, all).spacing(0);
    let page = w::scrolled_window(page)
        .width_request(m.size.0 as i32)
        .height_request(m.size.1 as i32);
    // It takes the focus with a press on what is in it and has no use for one.
    w::stack([w::stack_page("page", "Page", page)])
}

fn run(page: Page, all: &[Do]) -> Seen {
    let told: Rc<RefCell<Vec<String>>> = Rc::default();
    let sink = Rc::clone(&told);
    let settle = |steps: &mut Vec<ScriptStep<Msg>>| {
        steps.extend((0..4).map(|_| ScriptStep::Advance(Duration::from_millis(300))));
    };
    let mut steps = vec![ScriptStep::Event(InputEvent::KeyboardEnter {
        serial: 1,
        target: SurfaceTarget::Window,
    })];
    settle(&mut steps);
    let point = |x: f32, y: f32| {
        ScriptStep::Event(InputEvent::PointerEnter {
            x: x.into(),
            y: y.into(),
            serial: 2,
            target: SurfaceTarget::Window,
        })
    };
    for act in all.iter().cloned() {
        match act {
            Press(x, y, button) => {
                steps.push(point(x, y));
                // What the press does by itself is done before the release.
                for pressed in [true, false] {
                    steps.push(ScriptStep::Event(InputEvent::PointerButton {
                        button,
                        pressed,
                        serial: 3,
                        time_ms: 0,
                    }));
                    settle(&mut steps);
                }
            }
            Wheel(x, y) => {
                steps.push(point(x, y));
                steps.push(ScriptStep::Event(InputEvent::Scroll(Scroll {
                    dx: 0.0,
                    dy: 40.0,
                    source: ScrollSource::Wheel,
                    stop: false,
                    time_ms: 0,
                })));
            }
            Key(sym) => steps.extend([true, false].map(|pressed| {
                let keysym = xkb::Keysym::from(sym);
                ScriptStep::Event(InputEvent::Key(KeyEvent {
                    keycode: 0,
                    keysym,
                    base: keysym,
                    utf8: None,
                    mods: Mods::empty(),
                    consumed: Mods::empty(),
                    pressed,
                    repeat: false,
                    serial: 4,
                    time_ms: 0,
                }))
            })),
            Move(x, y) => steps.push(point(x, y)),
            Enter => steps.push(ScriptStep::Event(InputEvent::KeyboardEnter {
                serial: 5,
                target: SurfaceTarget::Window,
            })),
            Leave => steps.push(ScriptStep::Event(InputEvent::KeyboardLeave)),
            Tell(msg) => steps.push(ScriptStep::Message(msg)),
        }
        settle(&mut steps);
    }
    steps.push(ScriptStep::Capture);
    let dir = tempfile::tempdir().expect("a directory");
    let report = dir.path().join("report");
    let update = move |m: &mut Page, msg: Msg| {
        sink.borrow_mut().push(format!("{msg:?}"));
        match msg {
            Msg::Chosen(at) => m.selected = m.instead.unwrap_or(at),
            Msg::Clicked | Msg::LetGo => {}
            Msg::Items(count) => m.items = count,
            Msg::Off => m.is_on = false,
            Msg::Gone => m.is_there = false,
        }
        Cmd::None
    };
    let frames = App::new(page, update, view)
        .with_sheet(CompiledSheet::compile(SHEET))
        .with_fonts(FontDatabase::new())
        .with_icons(IconTheme::from_icon_env(&IconEnv::from_env()))
        .with_probe_report(report.clone())
        .run_offscreen(page.size, Rc::new(ManualClock::new()), steps)
        .expect("offscreen run");
    let text = std::fs::read_to_string(report).expect("the report");
    let last = text.rsplit("frame ").next().expect("a frame");
    let at = last.lines().filter_map(|line| {
        let mut parts = line.strip_prefix("alloc ")?.split(' ');
        let id = parts.next()?.to_string();
        let all: Vec<f32> = parts.map(|n| n.parse().expect("a number")).collect();
        Some((id, (all[0], all[1], all[2], all[3])))
    });
    let at = at.collect();
    let told = told.borrow().clone();
    Seen { at, told, frames }
}

fn middle((x, y, width, height): Box4) -> (f32, f32) {
    (x + width / 2.0, y + height / 2.0)
}

/// A click on the drop-down, which opens its list.
fn open(page: Page) -> Do {
    let (x, y) = middle(run(page, &[]).at("it"));
    Press(x, y, LEFT)
}

/// It is right below its button, from the left edge of that on and as wide or wider, over what is
/// there, which does not move. Where there is more room above it is there, no larger than the
/// room, and in the window whatever its width.
// Mutation checks: leave it in the page; have it no wider than its rows; have it always below, or
// always above; leave its height; leave it past the right edge; paint it with its parent.
#[test]
fn the_list_is_over_the_page_beside_its_button() {
    let closed = run(PAGE, &[]);
    let opened = run(PAGE, &[open(PAGE)]);
    for id in ["it", "next"] {
        assert_eq!(opened.at(id), closed.at(id), "{id}");
    }
    let button = closed.at("it");
    let list = opened.list().expect("open");
    assert!(closed.list().is_none());
    assert_eq!((list.0, list.1), (button.0, button.1 + button.3));
    assert_eq!((list.2, list.3), (button.2, 3.0 * 20.0 + 2.0));
    // Over the button that comes next, and the row that it is at in all of its width.
    let next = middle(closed.at("next"));
    assert_eq!(closed.color(button.0 + 20.0, next.1), (0, 255, 0));
    assert_eq!(opened.color(button.0 + 20.0, list.1 + 30.0), (0, 0, 255));
    for x in [list.0 + 2.0, list.0 + list.2 - 3.0] {
        assert_eq!(opened.color(x, list.1 + 10.0), (255, 0, 0));
    }

    let wide = Page { chars: 14, ..PAGE };
    let list = run(wide, &[open(wide)]).list().expect("open");
    let button = run(wide, &[]).at("it");
    assert!(list.2 >= button.2 && list.2 > 80.0, "{list:?} {button:?}");

    // (Above, how many rows): with room for all of them, and in a low window for some.
    for (before, height, items, is_above) in [
        (200, 260, 3, true),
        (100, 260, 30, false),
        (140, 260, 30, true),
        (40, 90, 30, true),
    ] {
        let page = Page {
            size: (300, height),
            before: (before, 10),
            items,
            ..PAGE
        };
        let (button, seen) = (run(page, &[]).at("it"), run(page, &[open(page)]));
        let list = seen.list().expect("open");
        let what = format!("{before} {height}: {list:?} {button:?}");
        let (top, bottom) = (list.1, list.1 + list.3);
        assert!(top >= 0.0 && bottom <= height as f32, "{what}");
        match is_above {
            true => assert_eq!(bottom, button.1, "{what}"),
            false => assert_eq!(top, button.1 + button.3, "{what}"),
        }
        if items == 30 {
            let room = if is_above {
                button.1
            } else {
                height as f32 - top
            };
            assert_eq!(list.3, room.min(242.0), "{what}");
        }
        // The last one can be got to.
        let there = seen.told.len();
        let keys = [keysyms::KEY_End, keysyms::KEY_Return].map(Key);
        let last = run(page, &[&[open(page)][..], &keys].concat());
        assert_eq!(last.told[there..], [format!("Chosen({})", items - 1)]);
        let end = run(page, &[open(page), Key(keysyms::KEY_End)]);
        let (x, y) = (list.0 + 3.0, bottom - 10.0);
        assert_eq!(end.color(x, y), (255, 0, 0), "{what}");
    }

    let right = Page {
        before: (30, 230),
        chars: 14,
        ..PAGE
    };
    let list = run(right, &[open(right)]).list().expect("open");
    assert!(list.0 >= 0.0 && list.0 + list.2 <= 300.0, "{list:?}");
}

/// A row is chosen by a click, also over something else that takes one. A press beside the list
/// closes it and does nothing else, not even to its own button; the next one does what it says.
/// The right button closes it as well.
// Mutation checks: hit what is below; press that as well; have a press on its button open it
// again; leave the release to what is there; do not close it by the right one.
#[test]
fn a_press_is_for_the_list_or_closes_it() {
    let list = run(PAGE, &[open(PAGE)]).list().expect("open");
    let next = middle(run(PAGE, &[]).at("next"));
    let row = |at: f32| Press(list.0 + 20.0, list.1 + 1.0 + 20.0 * at + 10.0, LEFT);
    for at in [1, 2] {
        let seen = run(PAGE, &[open(PAGE), row(at as f32)]);
        assert_eq!(seen.told, [format!("Chosen({at})")]);
        assert!(seen.list().is_none());
    }

    let beside = [
        (280.0, 200.0),
        (280.0, next.1),
        middle(run(PAGE, &[]).at("it")),
    ];
    for button in [LEFT, RIGHT] {
        for (x, y) in beside {
            let seen = run(PAGE, &[open(PAGE), Press(x, y, button)]);
            assert!(seen.list().is_none(), "{x} {y} {button}");
            // The right one goes on to what is there.
            let goes_on = button == RIGHT && y == 200.0;
            let told: &[&str] = if goes_on { &["LetGo"] } else { &[] };
            assert_eq!(seen.told, told, "{x} {y} {button}");
        }
    }
    let (x, y) = (280.0, next.1);
    let on_next = || Press(x, y, LEFT);
    assert_eq!(run(PAGE, &[on_next()]).told, ["Clicked"]);
    let twice = run(PAGE, &[open(PAGE), on_next(), on_next()]);
    assert_eq!(twice.told, ["Clicked"]);
    let again = run(PAGE, &[open(PAGE), open(PAGE), open(PAGE)]);
    assert!(again.list().is_some(), "its button opens it again");
}

/// The wheel scrolls the list, and the page never through it; beside the list it closes that, and
/// scrolls the page. The keyboard goes on where it was after each of what closes the list, and
/// not to the page while it is open.
// Mutation checks: pass the wheel on at the list's end; leave the list open; leave Page Down to the page;
// leave it open in a window that the user left.
#[test]
fn the_page_and_the_window_close_the_list() {
    let page = Page { items: 30, ..PAGE };
    let list = run(page, &[open(page)]).list().expect("open");
    let inside = || Wheel(list.0 + 10.0, list.1 + 30.0);
    let many: Vec<Do> = [open(page)]
        .into_iter()
        .chain((0..12).map(|_| inside()))
        .collect();
    let seen = run(page, &many);
    assert_eq!(seen.at("next"), run(page, &[]).at("next"));
    assert_eq!(seen.list(), Some(list));
    // Nor where there is nothing to scroll in the list.
    let short = run(PAGE, &[open(PAGE), inside()]);
    assert_eq!(short.at("next"), run(PAGE, &[]).at("next"));
    assert!(short.list().is_some());
    // By as many rows as there are to be seen.
    let [up, down, enter] = [
        keysyms::KEY_Page_Up,
        keysyms::KEY_Page_Down,
        keysyms::KEY_Return,
    ]
    .map(Key);
    let seen = run(page, &[open(page), down.clone(), down, up, enter]);
    assert_eq!(seen.told, ["Chosen(7)"]);

    let seen = run(page, &[open(page), Wheel(290.0, 250.0)]);
    assert!(seen.list().is_none());
    assert!(seen.at("next").1 < run(page, &[]).at("next").1);

    let beside = Press(290.0, 250.0, LEFT);
    for close in [Leave, beside, Key(keysyms::KEY_Escape)] {
        let seen = run(page, &[open(page), close.clone()]);
        assert!(seen.list().is_none());
        let keys = [keysyms::KEY_space, keysyms::KEY_Down, keysyms::KEY_Return].map(Key);
        let seen = run(page, &[&[open(page), close][..], &keys].concat());
        assert_eq!(seen.told, ["Chosen(1)"]);
    }
    let seen = run(page, &[open(page), Key(keysyms::KEY_Tab)]);
    assert!(seen.list().is_none());
}

/// While it is open the application goes on: other items are listed at once, and the list goes
/// with none left, or as the drop-down is disabled or gone.
// Mutation checks: leave it open for one that is disabled; or without items; open one that has none.
#[test]
fn the_list_follows_the_application() {
    let height = |all: &[Do]| run(PAGE, all).list().map(|list| list.3);
    assert_eq!(height(&[open(PAGE)]), Some(62.0));
    assert_eq!(height(&[open(PAGE), Tell(Msg::Items(5))]), Some(102.0));
    assert_eq!(height(&[open(PAGE), Tell(Msg::Items(1))]), Some(22.0));
    for end in [Msg::Items(0), Msg::Off, Msg::Gone] {
        assert_eq!(height(&[open(PAGE), Tell(end)]), None);
    }
    assert_eq!(height(&[Tell(Msg::Items(0)), open(PAGE)]), None);
    let gone = run(PAGE, &[open(PAGE), Tell(Msg::Gone)]);
    assert_eq!(
        gone.color(50.0, 100.0),
        (0, 0, 0),
        "nothing is painted of it"
    );
}

/// The button says what the application has selected, which may be what it was, or another one than
/// was chosen.
// Mutation check: have `pick` select it at once.
#[test]
fn the_button_says_what_is_selected() {
    let keys = [keysyms::KEY_End, keysyms::KEY_Return].map(Key);
    let button = |page: Page, all: &[Do]| {
        let seen = run(page, all);
        let (x, y, width, height) = seen.at("it");
        let rows = y as u32..(y + height) as u32;
        let all = rows.flat_map(|y| (x as u32..(x + width) as u32).map(move |x| (x, y)));
        all.map(|(x, y)| seen.color(x as f32, y as f32))
            .collect::<Vec<_>>()
    };
    let with = |selected: usize| button(Page { selected, ..PAGE }, &[]);
    assert!(with(0) != with(1) && with(1) != with(2), "it is to be seen");
    for (instead, then) in [(None, 2), (Some(0), 0), (Some(1), 1)] {
        let page = Page { instead, ..PAGE };
        let seen = button(page, &[&[open(page)][..], &keys].concat());
        assert!(seen == with(then), "{instead:?}");
    }
}

/// The row of what is selected is marked, wherever the keyboard goes.
// Mutation checks: mark none; mark the one that the keyboard is at.
#[test]
fn the_selected_row_is_marked() {
    let page = Page {
        selected: 1,
        ..PAGE
    };
    let seen = run(page, &[open(page), Key(keysyms::KEY_Down)]);
    let list = seen.list().expect("open");
    let rows = [0.0, 1.0, 2.0].map(|at| seen.color(list.0 + 20.0, list.1 + 11.0 + 20.0 * at));
    assert_eq!(rows, [(0, 0, 255), (255, 255, 0), (255, 0, 0)]);
}

/// The keys are for the list however it was opened: also by the pointer, which goes on over it,
/// and by the press that has the window get the keyboard, before or after.
// Mutation checks: leave the focus where it was with a press; have the row below the pointer be
// the one that the keyboard is at.
#[test]
fn the_keys_are_for_a_list_that_the_pointer_opened() {
    let list = run(PAGE, &[open(PAGE)]).list().expect("open");
    let over = Move(list.0 + 20.0, list.1 + 51.0);
    let space = Key(keysyms::KEY_space);
    for before in [
        vec![open(PAGE)],
        vec![open(PAGE), over.clone()],
        vec![Leave, Enter, open(PAGE), over.clone()],
        vec![Leave, open(PAGE), Enter, over],
        vec![open(PAGE), Key(keysyms::KEY_Escape), space],
    ] {
        let keys = [keysyms::KEY_Down, keysyms::KEY_Return].map(Key);
        assert_eq!(
            run(PAGE, &[before, keys.to_vec()].concat()).told,
            ["Chosen(1)"]
        );
    }
}
