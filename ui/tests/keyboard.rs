//! Every widget kind of the gallery, by keyboard: Tab reaches it, the focus
//! shows, its keys work, and an insensitive one is left alone. And that what a
//! widget is told to say is drawn.

use std::cell::RefCell;
use std::fmt::Debug;
use std::rc::Rc;
use std::time::Duration;

use icedtea_ui::anim::ManualClock;
use icedtea_ui::css::cascade::CompiledSheet;
use icedtea_ui::css::value::{IconRef, Rgba};
use icedtea_ui::gallery::{GalleryModel, GalleryMsg, Sample, Theme, own_kinds, sample};
use icedtea_ui::icons::IconTheme;
use icedtea_ui::layout::Align;
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::app::{Frames, ScriptStep};
use icedtea_ui::view::builders as w;
use icedtea_ui::view::{App, Cmd, Kind, View};
use icedtea_ui::widgets::Orientation;
use icedtea_ui::widgets::button::ButtonExt;
use icedtea_ui::widgets::menu_button::MenuButtonExt;
use icedtea_ui::widgets::scale::ScaleExt;
use icedtea_ui::widgets::search_bar::SearchBarExt;
use icedtea_ui::widgets::types::SelectionMode;
use icedtea_ui::window::keyboard::{KeyEvent, Mods};
use icedtea_ui::window::{InputEvent, SurfaceTarget};
use icedtea_ui::{BUNDLED_ADWAITA_DARK, BUNDLED_ADWAITA_LIGHT};
use xkbcommon::xkb::{self, keysyms};

const SIZE: (u32, u32) = (300, 260);

/// What a user does.
#[derive(Clone, Copy)]
enum Do {
    /// Press and let go of a key.
    Key(u32),
    /// The same with others held.
    With(Mods, u32),
    Click(f64, f64),
}

const TAB: Do = Do::Key(keysyms::KEY_Tab);
const UP: Do = Do::Key(keysyms::KEY_Up);
const DOWN: Do = Do::Key(keysyms::KEY_Down);
const LEFT: Do = Do::Key(keysyms::KEY_Left);
const RIGHT: Do = Do::Key(keysyms::KEY_Right);
const SPACE: Do = Do::Key(keysyms::KEY_space);
const RETURN: Do = Do::Key(keysyms::KEY_Return);
const ESCAPE: Do = Do::Key(keysyms::KEY_Escape);
const END: Do = Do::Key(keysyms::KEY_End);
const HOME: Do = Do::Key(keysyms::KEY_Home);

thread_local! {
    /// How many messages there were, for a view that changes with them.
    static TOLD: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// `sheet`, compiled once: it is most of the time these tests take.
fn compiled(sheet: &str) -> CompiledSheet {
    thread_local! {
        static DONE: RefCell<Vec<(String, CompiledSheet)>> = const { RefCell::new(Vec::new()) };
    }
    DONE.with_borrow_mut(|done| {
        if let Some((_, compiled)) = done.iter().find(|(css, _)| css == sheet) {
            return compiled.clone();
        }
        let compiled = CompiledSheet::compile(sheet);
        done.push((sheet.to_owned(), compiled.clone()));
        compiled
    })
}

/// Do `all` to `view`, with a frame before and after each. What it told the
/// application, and the frames.
fn play<Msg: Clone + Debug + 'static>(
    sheet: &str,
    view: impl Fn() -> View<Msg> + 'static,
    all: &[Do],
) -> (Vec<String>, Frames) {
    let log: Rc<RefCell<Vec<String>>> = Rc::default();
    let sink = Rc::clone(&log);
    let settle = || {
        // More than one frame: some have their rows only after the first.
        (0..3)
            .map(|_| ScriptStep::Advance(Duration::from_millis(300)))
            .chain([ScriptStep::Capture])
    };
    let mut steps = vec![ScriptStep::Event(InputEvent::KeyboardEnter {
        serial: 1,
        target: SurfaceTarget::Window,
    })];
    steps.extend(settle());
    for act in all {
        let (mods, act) = match *act {
            Do::With(mods, sym) => (mods, Do::Key(sym)),
            act => (Mods::empty(), act),
        };
        match act {
            Do::With(..) => {}
            Do::Key(sym) => steps.extend([true, false].map(|pressed| {
                let keysym = xkb::Keysym::from(sym);
                ScriptStep::Event(InputEvent::Key(KeyEvent {
                    keycode: 0,
                    keysym,
                    base: keysym,
                    utf8: None,
                    mods,
                    consumed: Mods::empty(),
                    pressed,
                    repeat: false,
                    serial: 2,
                    time_ms: 0,
                }))
            })),
            Do::Click(x, y) => {
                steps.push(ScriptStep::Event(InputEvent::PointerEnter {
                    x,
                    y,
                    serial: 3,
                    target: SurfaceTarget::Window,
                }));
                steps.extend([true, false].map(|pressed| {
                    ScriptStep::Event(InputEvent::PointerButton {
                        button: icedtea_ui::window::layer::BTN_LEFT,
                        pressed,
                        serial: 4,
                        time_ms: 0,
                    })
                }));
            }
        }
        steps.extend(settle());
    }
    let frames = App::new(
        (),
        move |(): &mut (), msg: Msg| {
            TOLD.set(TOLD.get() + 1);
            sink.borrow_mut().push(format!("{msg:?}").replace('"', ""));
            Cmd::None
        },
        move |()| view(),
    )
    .with_sheet(compiled(sheet))
    .with_fonts(FontDatabase::new())
    .with_icons(IconTheme::from_env())
    .run_offscreen(SIZE, Rc::new(ManualClock::new()), steps)
    .expect("offscreen run");
    let told = log.borrow().clone();
    (told, frames)
}

/// How many pixels two frames differ in.
fn changed(a: (&Frames, usize), b: (&Frames, usize)) -> usize {
    (0..SIZE.1)
        .flat_map(|y| (0..SIZE.0).map(move |x| (x, y)))
        .filter(|&(x, y)| a.0.pixel(a.1, x, y) != b.0.pixel(b.1, x, y))
        .count()
}

fn told<Msg: Clone + Debug + 'static>(
    view: impl Fn() -> View<Msg> + 'static,
    all: &[Do],
) -> Vec<String> {
    // The theme has no part in what a key does.
    play("button, row, tab { min-height: 20px; }", view, all).0
}

/// The gallery's sample of `kind`.
fn own(kind: Kind) -> View<GalleryMsg> {
    match sample(kind, &GalleryModel::new(Theme::Light, Some(kind))) {
        Sample::Own(view) => view,
        Sample::Within(other) => panic!("{kind:?} is in {other:?}"),
    }
}

/// The kinds Tab should reach.
fn usable() -> impl Iterator<Item = Kind> {
    own_kinds()
        .into_iter()
        .filter(|kind| kind.is_focusable_by_default())
}

/// Mutation check: take any `focus_ring` or `mirror_focus` away, or the class
/// out of `build_controller`.
#[test]
fn tab_reaches_every_widget_that_can_be_used_and_the_focus_shows() {
    let unseen: Vec<_> = usable()
        .filter(|&kind| {
            let (_, frames) = play(BUNDLED_ADWAITA_LIGHT, move || own(kind), &[TAB]);
            changed((&frames, 0), (&frames, 1)) < 8
        })
        .collect();
    assert!(unseen.is_empty(), "{unseen:?}");
}

/// Mutation check: have `navigate` take an insensitive widget.
#[test]
fn an_insensitive_widget_is_skipped() {
    untouched(|view| view.sensitive(false));
}

/// Mutation check: add the class of `build_controller` after the properties.
#[test]
fn a_widget_can_be_left_out_of_the_tab_order() {
    untouched(|view| view.focusable(false));
}

fn untouched(change: fn(View<GalleryMsg>) -> View<GalleryMsg>) {
    let taken: Vec<_> = usable()
        .filter(|&kind| {
            let view = move || change(own(kind));
            let (told, frames) = play(BUNDLED_ADWAITA_DARK, view, &[TAB, DOWN]);
            changed((&frames, 0), (&frames, 2)) > 0 || !told.is_empty()
        })
        .collect();
    assert!(taken.is_empty(), "{taken:?}");
}

/// Mutation check: take the text or the icon off any of the parts these are
/// shown on, or the part out of `reserved_total`.
#[test]
fn what_a_widget_says_is_drawn() {
    type Make = fn(&'static str) -> View<()>;
    let all: [(&str, Make); 20] = [
        ("toggle button", |s| w::toggle_button(s)),
        ("menu button", |s| w::menu_button(s)),
        ("button icon", |s| {
            ButtonExt::icon(View::new(Kind::Button), icon_for(s))
        }),
        ("toggle button icon", |s| {
            ButtonExt::icon(View::new(Kind::ToggleButton), icon_for(s))
        }),
        ("menu button icon", |s| {
            MenuButtonExt::icon(View::new(Kind::MenuButton), icon_for(s))
        }),
        ("drop-down", |s| w::drop_down(&[s])),
        ("expander", |s| w::expander(s, w::label("in it"))),
        ("font button", |s| w::font_dialog_button(s)),
        ("colour button", |s| {
            let r = if s == "One" { 1.0 } else { 0.5 };
            w::color_dialog_button(Rgba {
                r,
                g: 0.0,
                b: 0.0,
                a: 1.0,
            })
        }),
        ("header bar", |s| w::HeaderBarExt::title(w::header_bar(), s)),
        ("stack switcher", |s| {
            w::stack_switcher(Rc::from([page_info(s)]))
        }),
        ("stack sidebar", |s| {
            w::stack_sidebar(Rc::from([page_info(s)])).height_request(80)
        }),
        ("alert title", |s| w::alert_dialog(s)),
        ("alert detail", |s| {
            w::AlertDialogExt::detail(w::alert_dialog("Title"), s)
        }),
        ("alert button", |s| {
            w::AlertDialogExt::buttons(w::alert_dialog("Title"), [s])
        }),
        ("about", |s| w::about_dialog(s)),
        ("about comments", |s| {
            w::AboutDialogExt::comments(w::about_dialog("Program"), s)
        }),
        ("menu item", |s| {
            w::popover_menu([w::popover_menu_item(s).key("one")])
        }),
        ("column", |s| {
            w::column_view(items(3), [w::column_view_column(s, rows())])
        }),
        ("grid view", |s| {
            let list = [icedtea_ui::view::ListItem {
                id: 0,
                text: Rc::from(s),
                subtitle: None,
                icon: None,
            }];
            w::grid_view(Rc::from(list), rows())
                .width_request(200)
                .height_request(60)
        }),
    ];
    let mut wrong = Vec::new();
    for (name, make) in all {
        let [one, two] =
            ["One", "Two"].map(|s| play(BUNDLED_ADWAITA_LIGHT, move || make(s), &[]).1);
        if changed((&one, 0), (&two, 0)) < 8 {
            wrong.push(name);
        }
    }
    assert!(wrong.is_empty(), "not drawn: {wrong:?}");
}

fn icon_for(s: &str) -> IconRef {
    let name = if s == "One" {
        "folder"
    } else {
        "image-missing"
    };
    IconRef::Theme {
        name: Rc::from(name),
    }
}

fn page_info(title: &str) -> icedtea_ui::widgets::types::StackPageInfo {
    icedtea_ui::widgets::types::StackPageInfo {
        name: Rc::from("page"),
        title: Rc::from(title),
        icon: None,
        needs_attention: false,
    }
}

fn items(count: u64) -> Rc<[icedtea_ui::view::ListItem]> {
    (0..count)
        .map(|id| icedtea_ui::view::ListItem {
            id,
            text: Rc::from(format!("Row {id}")),
            subtitle: None,
            icon: None,
        })
        .collect()
}

fn rows() -> icedtea_ui::widgets::types::ItemFactory {
    icedtea_ui::widgets::types::ItemFactory::label_only()
}

/// Fixed boxes, so that the clicks below know where they go: rows of 60, with
/// 40 of a child in the middle.
const ROWS: &str = "row, flowboxchild { min-width: 300px; min-height: 60px; }
    button, entry { min-width: 100px; min-height: 40px; }
    row:selected, flowboxchild:selected { background-color: red; }";

/// One of each: text, a button, an entry.
fn in_rows(flow: bool) -> View<String> {
    let children = [
        w::label("text"),
        w::button("press").on_click("pressed".to_owned()),
        w::entry("typed").on_focus_in("entry".to_owned()),
    ];
    let list = if flow {
        w::FlowBoxExt::max_children_per_line(
            w::FlowBoxExt::min_children_per_line(w::flow_box(children), 1),
            1,
        )
    } else {
        w::list_box(children.map(w::list_box_row))
    };
    w::box_(
        Orientation::Vertical,
        [list.on_selected(|i| format!("selected {i}"))],
    )
}

/// Mutation check: have the row handle the press again (`is_list_item`), or
/// the flow box act in the capture phase.
#[test]
fn a_click_on_a_row_selects_it_and_what_is_in_it_still_works() {
    for flow in [false, true] {
        // The list is centred: 260 high, three rows of 60.
        let row = |n: f64| 40.0 + 60.0 * n + 30.0;
        let view = move || in_rows(flow);
        let click = |x, y| play(ROWS, view, &[Do::Click(x, y)]).0;
        assert_eq!(click(10.0, row(0.0)), ["selected 0"], "flow box: {flow}");
        assert_eq!(click(10.0, row(2.0)), ["selected 2"], "flow box: {flow}");
        assert_eq!(click(150.0, row(1.0)), ["pressed"], "flow box: {flow}");
        assert_eq!(click(150.0, row(2.0)), ["entry"], "flow box: {flow}");
    }
}

/// Mutation check: have `ListBoxC` or `FlowBoxC` keep its own cursor when the
/// focus is in a row, or leave the focus behind.
#[test]
fn the_keyboard_goes_from_row_to_row_and_into_them() {
    for flow in [false, true] {
        let view = move || in_rows(flow);
        let next = if flow { RIGHT } else { DOWN };
        let told = |all: &[Do]| play(ROWS, view, all).0;
        assert_eq!(
            told(&[TAB, next, next]),
            ["selected 1", "selected 2"],
            "flow box: {flow}"
        );
        // From the first row to the second, and on to the button in it.
        assert_eq!(told(&[TAB, TAB, TAB, SPACE]), ["pressed"], "flow: {flow}");
        assert_eq!(
            told(&[TAB, next, TAB, RETURN]),
            ["selected 1", "pressed"],
            "flow box: {flow}: the focus went to the row"
        );
        assert_eq!(
            told(&[TAB, END, HOME]),
            ["selected 2", "selected 0"],
            "flow box: {flow}"
        );
    }
}

/// Mutation check: have `beside` take any child.
#[test]
fn the_keyboard_goes_past_an_insensitive_row() {
    for flow in [false, true] {
        let view = move || {
            let on = [true, false, true];
            if flow {
                let child = |on| {
                    View::new(Kind::FlowBoxChild)
                        .child(w::label("a"))
                        .sensitive(on)
                };
                on.map(child)
                    .into_iter()
                    .fold(View::new(Kind::FlowBox), View::child)
            } else {
                w::list_box(on.map(|on| w::list_box_row(w::label("a")).sensitive(on)))
            }
            .on_selected(|i| i)
        };
        let told = play(ROWS, view, &[TAB, DOWN, DOWN, UP]).0;
        assert_eq!(told, ["2", "0"], "flow box: {flow}");
    }
}

/// Mutation check: swap any two keys of a widget, or drop one.
#[test]
fn the_keys_of_each_widget_work() {
    let gallery = |kind: Kind, all: &[Do]| told(move || own(kind), all);
    let clicked = |n: usize| vec!["1".to_owned(); n];

    // A scale starts at the gallery's 0..100.
    let scale = |orientation, inverted| {
        move || {
            ScaleExt::value(w::scale(0.0, 100.0), 50.0)
                .orientation(orientation)
                .inverted(inverted)
                .on_value_changed(|v| v)
        }
    };
    let keys = [RIGHT, UP, LEFT, DOWN, HOME, END];
    let over = |v: [f64; 6]| v.map(|v| format!("{v:?}")).to_vec();
    assert_eq!(
        told(
            scale(Orientation::Horizontal, false),
            &[&[TAB][..], &keys].concat()
        ),
        over([51.0, 52.0, 51.0, 50.0, 0.0, 100.0])
    );
    assert_eq!(
        told(
            scale(Orientation::Horizontal, true),
            &[&[TAB][..], &keys].concat()
        ),
        over([49.0, 50.0, 51.0, 50.0, 0.0, 100.0])
    );
    assert_eq!(
        told(
            scale(Orientation::Vertical, false),
            &[&[TAB][..], &keys].concat()
        ),
        over([51.0, 50.0, 49.0, 50.0, 0.0, 100.0])
    );
    let page = Do::Key(keysyms::KEY_Prior);
    assert_eq!(
        told(scale(Orientation::Horizontal, false), &[TAB, page]),
        ["60.0"]
    );

    // From the 27th of August 2026 into September, and back.
    let day = |all: &[Do]| {
        told(
            || w::calendar(2026, 8, 27).on_date_selected(str::to_owned),
            &[&[TAB][..], all, &[SPACE]].concat(),
        )
    };
    assert_eq!(day(&[]), ["2026-08-27"]);
    assert_eq!(day(&[RIGHT, RIGHT]), ["2026-08-29"]);
    assert_eq!(day(&[DOWN]), ["2026-09-03"]);
    assert_eq!(day(&[DOWN, UP, LEFT]), ["2026-08-26"]);
    assert_eq!(day(&[page]), ["2026-07-27"]);

    let list = || w::drop_down(&["a", "b", "c"]).on_selected(|i| i);
    assert_eq!(told(list, &[TAB, SPACE, DOWN, DOWN, RETURN]), ["2"]);
    assert_eq!(told(list, &[TAB, RETURN, END, UP, SPACE]), ["1"]);
    assert_eq!(
        told(list, &[TAB, SPACE, DOWN, ESCAPE, SPACE, RETURN]),
        ["0"],
        "closed without a choice, it is back at the selected one"
    );

    let switcher = || {
        w::stack_switcher(Rc::from([page_info("a"), page_info("b"), page_info("c")]))
            .on_selected(|i| i)
    };
    assert_eq!(
        told(switcher, &[TAB, RIGHT, RIGHT, RIGHT, LEFT]),
        ["1", "2", "1"]
    );
    assert_eq!(
        gallery(Kind::StackSidebar, &[TAB, DOWN]),
        ["PageChanged(1)"]
    );
    assert_eq!(gallery(Kind::Notebook, &[TAB, RIGHT]), ["PageChanged(1)"]);

    let ask =
        || w::AlertDialogExt::buttons(w::alert_dialog("Sure?"), ["No", "Yes"]).on_response(|i| i);
    assert_eq!(told(ask, &[TAB, RIGHT, SPACE, LEFT, RETURN]), ["1", "0"]);
    assert_eq!(
        gallery(Kind::PopoverMenu, &[TAB, DOWN, RETURN]),
        ["Selected(PopoverMenu, 1)"]
    );

    let menu = || w::menu_button("menu").child(w::button("in it").on_click(1));
    assert_eq!(told(menu, &[TAB, SPACE, TAB, SPACE]), clicked(1));
    assert_eq!(told(menu, &[TAB, TAB, SPACE]).len(), 0, "a closed menu");
    // Escape closes it from inside, and the button has the focus again.
    assert_eq!(
        told(menu, &[TAB, SPACE, TAB, ESCAPE, SPACE, TAB, SPACE]),
        clicked(1)
    );

    let fonts = |all: &[Do]| {
        told(
            || w::font_dialog("Nothing 11").on_change(str::to_owned),
            all,
        )
    };
    assert_eq!(fonts(&[TAB, DOWN]).len(), 1);
    let font = || w::font_dialog_button("Sans 11").on_click(1);
    assert_eq!(told(font, &[TAB, SPACE, RETURN]), clicked(2));

    // The second swatch of the second row, whatever its colour is.
    let red = Rgba {
        r: 1.0,
        g: 0.0,
        b: 0.0,
        a: 1.0,
    };
    let colors = move || w::color_dialog(red).on_value_changed(|v| v);
    let picked = told(colors, &[TAB, DOWN, RIGHT, SPACE]);
    let clicked_there = told(colors, &[TAB, RIGHT, DOWN, RETURN]);
    assert_eq!((picked.len(), &picked), (1, &clicked_there));
    assert_ne!(picked, told(colors, &[TAB, SPACE]));
}

/// The ring stays while the arrow keys go about inside a widget, and goes when
/// a key does anything else, as in GTK.
///
/// Mutation check: have `note_moved_within` do nothing.
#[test]
fn the_focus_still_shows_after_an_arrow_key() {
    for (kind, there, back) in [
        (Kind::Calendar, RIGHT, LEFT),
        (Kind::ColorDialog, RIGHT, LEFT),
        (Kind::Notebook, LEFT, LEFT),
        (Kind::StackSwitcher, LEFT, LEFT),
        (Kind::StackSidebar, UP, UP),
        (Kind::AlertDialog, RIGHT, LEFT),
        (Kind::PopoverMenu, DOWN, UP),
    ] {
        let (_, frames) = play(
            BUNDLED_ADWAITA_LIGHT,
            move || own(kind),
            &[TAB, there, back],
        );
        assert_eq!(changed((&frames, 1), (&frames, 3)), 0, "{kind:?}");
    }
    // Of a list, it is on the row the keyboard is at. (On a selected one the
    // theme's ring has the colour of the selection.)
    for kind in [Kind::ListView, Kind::GridView, Kind::ColumnView] {
        let view = move || w::ListBoxExt::selection_mode(own(kind), SelectionMode::None);
        let (_, frames) = play(BUNDLED_ADWAITA_LIGHT, view, &[TAB, DOWN, SPACE]);
        assert!(changed((&frames, 2), (&frames, 3)) > 8, "{kind:?}");
    }
}

/// Mutation check: have `reveal` do nothing.
#[test]
fn a_list_scrolls_to_where_the_keyboard_is() {
    let sheet = "row, child { min-height: 20px; min-width: 100px; }
        row:selected, child:selected { background-color: rgb(255, 0, 0); }";
    type Make = fn() -> View<usize>;
    let all: [Make; 2] = [
        || {
            w::list_view(items(40), rows())
                .on_selected(|i| i)
                .width_request(200)
                .height_request(110)
        },
        || {
            w::GridViewExt::max_columns(w::grid_view(items(40), rows()), 1)
                .on_selected(|i| i)
                .width_request(200)
                .height_request(110)
        },
    ];
    for make in all {
        // On the 14th, then on the last one, then back at the first. (A few more
        // than there is room for are there in any case.)
        let steps = [vec![TAB], vec![DOWN; 14], vec![END], vec![HOME]].concat();
        let (told, frames) = play(sheet, make, &steps);
        assert_eq!(told[told.len() - 3..], ["13", "39", "0"]);
        for at in [15, 16, 17] {
            let red = (0..SIZE.1)
                .flat_map(|y| (0..SIZE.0).map(move |x| (x, y)))
                .filter(|&(x, y)| frames.pixel(at, x, y) == Some((255, 0, 0, 255)))
                .count();
            // All of the row but its text.
            assert!(red > 1200, "after step {at}: {red}");
        }
    }
}

/// Mutation check: do not hide the pages that are not shown, or tell the tabs
/// apart by their number times a width.
#[test]
fn a_notebook_shows_one_page_and_its_tabs_are_where_they_are_drawn() {
    let sheet = "tab { min-width: 40px; min-height: 30px; }
        label { color: transparent; }
        button { min-width: 100px; min-height: 50px; background-color: rgb(0, 0, 255); }";
    let view = || {
        w::notebook([
            w::notebook_tab("a", w::button("").on_click(100)).key(0usize),
            w::notebook_tab("b", w::label("b")).key(1usize),
        ])
        .on_page_changed(|i| i)
    };
    let blue = |frames: &Frames, at: usize| {
        let row =
            |y| (0..SIZE.0).filter(move |&x| frames.pixel(at, x, y) == Some((0, 0, 255, 255)));
        let hits: Vec<_> = (0..SIZE.1)
            .flat_map(|y| row(y).map(move |x| (x, y)))
            .collect();
        hits
    };
    let (_, first) = play(sheet, view, &[TAB, RIGHT]);
    assert_eq!(blue(&first, 0).len(), 100 * 50, "the page is all there");
    assert_eq!(blue(&first, 2).len(), 0, "and gone on the next");
    let (x, y) = blue(&first, 0)[0];
    // Tabs of 40 above the middle of the page: the second one, then the page.
    let (told, _) = play(
        sheet,
        view,
        &[
            Do::Click(f64::from(x) + 50.0 + 20.0, f64::from(y) - 15.0),
            Do::Click(f64::from(x) + 50.0 - 20.0, f64::from(y) - 5.0),
        ],
    );
    assert_eq!(told, ["1", "0"]);
    let (told, _) = play(
        sheet,
        view,
        &[Do::Click(f64::from(x) + 90.0, f64::from(y) + 25.0)],
    );
    assert_eq!(told, ["100"], "a click on the page is the page's");
}

/// Mutation check: have `rebind` return without `seed`.
#[test]
fn a_list_that_was_empty_shows_the_items_it_gets() {
    let sheet =
        "row, child { min-height: 20px; min-width: 100px; background-color: rgb(255, 0, 0); }";
    for grid in [false, true] {
        TOLD.set(0);
        let view = move || {
            let model = items(if TOLD.get() > 0 { 3 } else { 0 });
            let list = if grid {
                w::grid_view(model, rows())
            } else {
                w::list_view(model, rows())
            };
            w::box_(
                Orientation::Vertical,
                [
                    w::button("fill").on_click(()),
                    list.width_request(200).height_request(100),
                ],
            )
        };
        let (_, frames) = play(sheet, view, &[TAB, SPACE]);
        let red = |at| {
            (0..SIZE.1)
                .flat_map(|y| (0..SIZE.0).map(move |x| (x, y)))
                .filter(|&(x, y)| frames.pixel(at, x, y) == Some((255, 0, 0, 255)))
                .count()
        };
        assert_eq!(red(0), 0, "grid: {grid}");
        assert!(red(2) > 3000, "grid: {grid}: {}", red(2));
    }
}

/// Mutation check: do not look at the close button in `SearchBarC::on_event`.
#[test]
fn a_search_bar_is_closed_by_its_button() {
    let sheet =
        "button.close { min-width: 40px; min-height: 40px; background-color: rgb(255, 0, 0); }";
    let view = || {
        let bar = SearchBarExt::search_mode(w::search_bar(w::label("in it")), true);
        SearchBarExt::show_close_button(bar, true).on_toggle(|on| on)
    };
    let (_, frames) = play(sheet, view, &[]);
    let red: Vec<_> = (0..SIZE.1)
        .flat_map(|y| (0..SIZE.0).map(move |x| (x, y)))
        .filter(|&(x, y)| frames.pixel(0, x, y) == Some((255, 0, 0, 255)))
        .collect();
    assert!(red.len() < 1600, "it has an icon on it: {}", red.len());
    let (x, y) = red[0];
    let click = Do::Click(f64::from(x) + 20.0, f64::from(y) + 20.0);
    assert_eq!(play(sheet, view, &[click]).0, ["false"]);
    let beside = Do::Click(f64::from(x) - 10.0, f64::from(y) + 20.0);
    assert!(play(sheet, view, &[beside]).0.is_empty());
}

/// Mutation check: draw the cursor of a text view never, or without the focus;
/// fill the selection in the colour of the text again.
#[test]
fn a_text_view_shows_its_cursor_and_the_text_that_is_selected() {
    let sheet = "@define-color theme_selected_bg_color rgb(0, 0, 255);
        textview { color: rgb(0, 0, 0); min-width: 200px; min-height: 40px; }";
    let view = || w::text_view("some text").on_change(|_| ());
    let dark = |frames: &Frames, at| {
        (0..SIZE.1)
            .flat_map(|y| (0..SIZE.0).map(move |x| (x, y)))
            .filter(|&(x, y)| matches!(frames.pixel(at, x, y), Some((0, 0, 0, 255))))
            .count()
    };
    let (_, frames) = play(sheet, view, &[TAB, END]);
    let more = changed((&frames, 0), (&frames, 2));
    // One wide (two between pixels), and as high as a line.
    assert!((8..40).contains(&more), "{more}");

    let mods = Mods::CTRL;
    let (_, frames) = play(sheet, view, &[TAB, Do::With(mods, keysyms::KEY_a)]);
    let more = dark(&frames, 2).saturating_sub(dark(&frames, 0));
    assert!(more < 40, "the text is still there to read: {more}");
    assert!(changed((&frames, 1), (&frames, 2)) > 300);
}

/// Mutation check: have `PanedC::place` do nothing.
#[test]
fn the_keyboard_moves_the_separator_of_a_paned() {
    let sheet = "separator { min-width: 5px; min-height: 5px; background-color: rgb(255, 0, 0); }";
    let at = |frames: &Frames, step: usize, vertical: bool| {
        let all = if vertical { SIZE.1 } else { SIZE.0 };
        (0..all).find(|&i| {
            let (x, y) = if vertical { (150, i) } else { (i, 130) };
            frames.pixel(step, x, y) == Some((255, 0, 0, 255))
        })
    };
    let big = Do::With(Mods::CTRL, keysyms::KEY_Right);
    for vertical in [false, true] {
        let view = move || {
            let along = if vertical {
                Orientation::Vertical
            } else {
                Orientation::Horizontal
            };
            let paned = w::paned(along, w::label("a"), w::label("b"));
            w::PanedExt::position(paned, 90)
                .width_request(300)
                .height_request(260)
        };
        let (_, frames) = play::<()>(sheet, view, &[TAB, big, LEFT, END, HOME]);
        assert_eq!(at(&frames, 0, vertical), Some(90), "vertical: {vertical}");
        assert_eq!(at(&frames, 2, vertical), Some(100), "vertical: {vertical}");
        assert_eq!(at(&frames, 3, vertical), Some(99), "vertical: {vertical}");
        let end = at(&frames, 4, vertical);
        let wide = |frames: &Frames| {
            let red = |(x, y)| frames.pixel(0, x, y) == Some((255, 0, 0, 255));
            let across = if vertical { SIZE.1 } else { SIZE.0 };
            (0..across)
                .filter(|&i| red(if vertical { (150, i) } else { (i, 130) }))
                .count()
        };
        assert!(end > Some(230), "vertical: {vertical}: {end:?}");
        assert_eq!(wide(&frames), 5, "vertical: {vertical}");
        assert!(at(&frames, 5, vertical) < Some(40), "vertical: {vertical}");
    }
}

/// Mutation check: let the list box act on Return from inside a row, or the
/// flow box select the child whose button or entry was pressed.
#[test]
fn what_is_in_a_row_is_used_without_the_row() {
    let content = |what: &str| {
        let inner = match what {
            "entry" => w::entry("typed").on_focus_in("entry".to_owned()),
            "button" => w::button("press").on_click("pressed".to_owned()),
            "insensitive" => w::button("press").sensitive(false),
            // It has no use for a press but that it can have the focus.
            _ => w::label("a long text").focusable(true),
        };
        w::box_(Orientation::Horizontal, [inner])
    };
    for flow in [false, true] {
        let view = move |what: &str| {
            let list = if flow {
                w::flow_box([content(what)])
            } else {
                w::list_box([w::list_box_row(content(what))])
            };
            list.on_selected(|i| format!("selected {i}"))
                .on_item_activated(|i| format!("activated {i}"))
        };
        let click = [Do::Click(150.0, 130.0)];
        let told = |what: &'static str, all: &[Do]| play("", move || view(what), all).0;
        let none: [&str; 0] = [];
        assert_eq!(told("button", &click), ["pressed"], "flow box: {flow}");
        assert_eq!(told("entry", &click), ["entry"], "flow box: {flow}");
        assert_eq!(told("label", &click), none, "flow box: {flow}");
        // GTK does not see an insensitive one: the press is on the row.
        assert_eq!(
            told("insensitive", &click).first().map(|s| &**s),
            Some("selected 0"),
            "flow box: {flow}"
        );
        assert_eq!(
            told("button", &[TAB, TAB, RETURN]),
            ["pressed"],
            "flow box: {flow}"
        );
    }
}

/// A paned that no longer has a position lays its children out as one that
/// never had, and one that is turned leaves nothing of the old axis behind.
///
/// Mutation check: take a position that is gone for 0, or do not undo what the
/// position did, or not on another axis.
#[test]
fn a_paned_forgets_a_position_that_is_taken_back() {
    let sheet = "separator { min-width: 5px; min-height: 5px; background-color: rgb(255, 0, 0); }
        label { background-color: rgb(0, 0, 255); }";
    let paned = |along: Orientation, position: Option<i32>| {
        let start = w::label("a").width_request(60).height_request(40);
        let end = w::label("b").halign(Align::End);
        let paned = w::paned(along, start, end);
        let paned = match position {
            Some(at) => w::PanedExt::position(paned, at),
            None => paned,
        };
        let next = w::button("next").on_click(());
        w::box_(
            Orientation::Vertical,
            [next, paned.width_request(280).height_request(180)],
        )
    };
    use Orientation::{Horizontal, Vertical};
    for (before, after) in [
        ((Horizontal, Some(120)), (Horizontal, None)),
        ((Vertical, Some(90)), (Vertical, None)),
        ((Horizontal, Some(120)), (Vertical, Some(90))),
        ((Vertical, Some(90)), (Horizontal, Some(120))),
        ((Horizontal, Some(120)), (Vertical, None)),
    ] {
        TOLD.set(0);
        let changing = move || {
            let (along, position) = if TOLD.get() == 0 { before } else { after };
            paned(along, position)
        };
        let (_, frames) = play::<()>(sheet, changing, &[TAB, SPACE]);
        let (_, fresh) = play::<()>(sheet, move || paned(after.0, after.1), &[TAB, SPACE]);
        assert!(changed((&frames, 0), (&frames, 2)) > 0);
        assert_eq!(
            changed((&frames, 2), (&fresh, 2)),
            0,
            "{before:?} to {after:?}"
        );
    }
}
