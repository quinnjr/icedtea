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
use icedtea_ui::icons::{IconEnv, IconTheme};
use icedtea_ui::layout::Align;
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::app::{Frames, ScriptStep};
use icedtea_ui::view::builders as w;
use icedtea_ui::view::{App, Cmd, EventKind, Handler, Kind, Prop, PropName, View};
use icedtea_ui::widgets::button::ButtonExt;
use icedtea_ui::widgets::menu_button::MenuButtonExt;
use icedtea_ui::widgets::popover::PopoverExt;
use icedtea_ui::widgets::scale::ScaleExt;
use icedtea_ui::widgets::search_bar::SearchBarExt;
use icedtea_ui::widgets::toggle_button::ToggleButtonExt;
use icedtea_ui::widgets::types::SelectionMode;
use icedtea_ui::widgets::window::window;
use icedtea_ui::widgets::{Orientation, Position};
use icedtea_ui::window::keyboard::{KeyEvent, Mods};
use icedtea_ui::window::layer::BTN_LEFT;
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
    /// The same with the right button.
    RightClick(f64, f64),
    /// An input method has this composed, with its caret at the first and marked up to the other.
    Compose(&'static str, i32, i32),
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
            Do::Compose(text, cursor_begin, cursor_end) => {
                steps.push(ScriptStep::Event(InputEvent::ImePreedit {
                    text: text.into(),
                    cursor_begin,
                    cursor_end,
                }));
            }
            Do::Key(sym) => steps.extend([true, false].map(|pressed| {
                let keysym = xkb::Keysym::from(sym);
                ScriptStep::Event(InputEvent::Key(KeyEvent {
                    keycode: 0,
                    keysym,
                    base: keysym,
                    // With one held that is the letter still.
                    utf8: (!mods.is_empty()).then(|| xkb::keysym_to_utf8(keysym)),
                    mods,
                    // As `Keymap::translate` has it, of a letter also where it is
                    // not held.
                    consumed: match u8::try_from(sym) {
                        Ok(letter) if letter.is_ascii_alphabetic() => Mods::SHIFT,
                        _ => Mods::empty(),
                    },
                    pressed,
                    repeat: false,
                    serial: 2,
                    time_ms: 0,
                }))
            })),
            Do::Click(x, y) | Do::RightClick(x, y) => {
                let button = match act {
                    Do::Click(..) => BTN_LEFT,
                    _ => BTN_LEFT + 1,
                };
                steps.push(ScriptStep::Event(InputEvent::PointerEnter {
                    x,
                    y,
                    serial: 3,
                    target: SurfaceTarget::Window,
                }));
                steps.extend([true, false].map(|pressed| {
                    ScriptStep::Event(InputEvent::PointerButton {
                        button,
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
    .with_icons(IconTheme::from_icon_env(&IconEnv::from_env()))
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

/// The gallery's sample of `kind`, open if it can be, with `child` in it as the
/// last there is, and telling everything that happens to it.
fn around(kind: Kind, child: View<GalleryMsg>) -> View<GalleryMsg> {
    let says = move |what: String| GalleryMsg::Changed(kind, what);
    let mut view = own(kind)
        .prop(PropName::Expanded, Prop::Bool(true))
        .prop(PropName::Reveal, Prop::Bool(true))
        .width_request(280)
        .height_request(240);
    for event in EventKind::ALL {
        let name = move |of: String| says(format!("{event:?} {of}"));
        view = match event {
            EventKind::Click | EventKind::Close => view.on(*event, Handler::Unit(name("".into()))),
            EventKind::Activate | EventKind::Selected | EventKind::PageChanged => view.on(
                *event,
                Handler::Index(Rc::new(move |i| name(i.to_string()))),
            ),
            EventKind::Response => view.on(
                *event,
                Handler::Index(Rc::new(move |i| name(i.to_string()))),
            ),
            EventKind::ValueChanged => view.on(
                *event,
                Handler::Float(Rc::new(move |x| name(x.to_string()))),
            ),
            EventKind::Toggle | EventKind::Expanded => view.on(
                *event,
                Handler::Bool(Rc::new(move |on| name(on.to_string()))),
            ),
            EventKind::Change => view.on(
                *event,
                Handler::Text(Rc::new(move |text| name(text.into()))),
            ),
            _ => view,
        };
    }
    view.child(child)
}

/// The middle of what is blue in the first of `frames`.
fn blue(frames: &Frames) -> Option<(f64, f64)> {
    let mut all = (0..SIZE.1)
        .flat_map(|y| (0..SIZE.0).map(move |x| (x, y)))
        .filter(|&(x, y)| frames.pixel(0, x, y) == Some((0, 0, 255, 255)));
    let first = all.next()?;
    let last = all.next_back()?;
    Some((
        f64::from(first.0 + last.0) / 2.0,
        f64::from(first.1 + last.1) / 2.0,
    ))
}

/// What is in a widget comes before it, whatever that has a use for: a press,
/// the focus, and every key while the focus is there.
///
/// Mutation check: have `deliver` ask no `captures`, or `is_for_child` say no,
/// or the `AlertDialog`, the `Paned` or the `PopoverMenu` take keys that were
/// not for itself.
#[test]
fn what_is_in_a_widget_has_its_keys_and_presses_first() {
    let sheet = "button, row, tab { min-height: 20px; }
        .it { background-color: rgb(0, 0, 255); color: transparent;
            min-width: 40px; min-height: 24px; }";
    let says = |text: &str| GalleryMsg::Search(text.to_owned());
    let mut hidden = Vec::new();
    for kind in own_kinds() {
        let with = move |child: View<GalleryMsg>| match kind {
            // The gallery's says where the pointer is.
            Kind::DrawingArea => View::new(kind).child(child),
            Kind::Stack => w::stack([child]),
            Kind::Notebook => w::notebook([w::notebook_tab("x", child)]),
            Kind::ListBox => around(kind, w::list_box_row(child)),
            Kind::FlowBox => around(kind, View::new(Kind::FlowBoxChild).child(child)),
            _ => around(kind, child),
        };
        let entry = move || {
            let child = w::entry("abc")
                .on_activate(says("enter"))
                .on_change(says)
                .on_focus_in(says("in"));
            with(child.class("it"))
        };
        let button = move || {
            let child = w::button("").on_click(says("click"));
            with(child.class("it"))
        };
        let Some((x, y)) = blue(&play(sheet, entry, &[]).1) else {
            hidden.push(kind);
            continue;
        };
        let click = [Do::Click(x, y)];
        let back = Do::Key(keysyms::KEY_BackSpace);
        let keys = [END, LEFT, back, RIGHT, back, RETURN];
        assert_eq!(
            play(sheet, entry, &[&click, &keys[..]].concat()).0,
            ["Search(in)", "Search(ac)", "Search(a)", "Search(enter)"],
            "an entry in a {kind:?}"
        );
        // These go from child to child by the keys that a button leaves.
        let goes_on = matches!(kind, Kind::ListBox | Kind::FlowBox);
        let arrows: &[Do] = if goes_on {
            &[]
        } else {
            &[LEFT, RIGHT, UP, DOWN, HOME, END]
        };
        assert_eq!(
            play(sheet, button, &[&click, arrows, &[SPACE, RETURN]].concat()).0,
            ["Search(click)"; 3],
            "a button in a {kind:?}"
        );
    }
    // They have no room for one.
    let without = [
        Kind::DropDown,
        Kind::ColorDialogButton,
        Kind::ColorDialog,
        Kind::FontDialogButton,
        Kind::FontDialog,
    ];
    assert_eq!(hidden, without);
}

/// Mutation check: have `HeaderBarC::place` detach the title it had wherever that
/// is now.
#[test]
fn a_header_bars_title_can_go_to_its_side() {
    let sheet = ".it { background-color: rgb(0, 0, 255); min-width: 40px; min-height: 24px; }";
    let bar = |section: &str| {
        let it = w::button("").class("it").on_click(()).key("it");
        let it = it.prop(PropName::Section, Prop::Str(Rc::from(section)));
        View::child(w::header_bar(), it).width_request(280)
    };
    for side in ["start", "end"] {
        let (_, anew) = play(sheet, move || bar(side), &[]);
        assert!(blue(&anew).is_some(), "at the {side}");
        let view = move || bar(if TOLD.get() == 0 { "title" } else { side });
        TOLD.set(0);
        let (x, y) = blue(&play(sheet, view, &[]).1).expect("the title");
        TOLD.set(0);
        let (_, moved) = play(sheet, view, &[Do::Click(x, y)]);
        assert_eq!(changed((&moved, 1), (&anew, 0)), 0, "at the {side}");
    }
}

/// A window has its shortcuts first, which an entry would write, and Return
/// last, for its default button.
///
/// Mutation check: have it capture nothing, or take Return in any phase.
#[test]
fn a_window_takes_its_shortcuts_and_leaves_the_rest() {
    let view = || {
        let entry = w::entry("abc").on_change(|_| "written").class("it");
        let default = w::button("").on_click("default").default_widget();
        let all = [entry, w::button("").on_click("other"), default];
        window(w::box_(Orientation::Vertical, all))
    };
    let sheet = "button { min-height: 20px; }
        .it { background-color: rgb(0, 0, 255); color: transparent; }";
    let (x, y) = blue(&play(sheet, view, &[]).1).expect("the entry");
    let minimize = Do::With(Mods::ALT, keysyms::KEY_h);
    let (said, _) = play(sheet, view, &[Do::Click(x, y), minimize, TAB, RETURN]);
    assert_eq!(said, ["other"]);
}

/// Mutation check: do not deliver `ActivateDefault`, or whatever `Activate` did.
#[test]
fn return_goes_to_a_windows_default_button_when_nothing_else_uses_it() {
    let with = |first: fn() -> View<&'static str>| {
        let view = move || {
            let default = w::button("").on_click("default").default_widget();
            window(w::box_(Orientation::Vertical, [first(), default]))
        };
        // It has the focus from the first one, and is pressed by the second.
        told(view, &[TAB, RETURN, RETURN])
    };
    let scale = || w::scale(0.0, 100.0).width_request(100);
    assert_eq!(with(scale), ["default"]);
    let read_only = || w::TextViewExt::editable(w::text_view("abc"), false);
    assert_eq!(with(read_only), ["default"]);
    let switch = || {
        let switch = w::switch(false).on_toggle(|_| "switched");
        switch.width_request(40).height_request(20)
    };
    assert_eq!(with(switch), ["switched"; 2]);
    let one_of = || {
        let on = w::toggle_button("a").active(true).group("g");
        on.on_toggle(|_| "toggled")
    };
    assert!(with(one_of).is_empty(), "it is on, and stays");
}

/// Mutation check: have an entry or a text view write whatever a key says.
#[test]
fn a_shortcut_of_a_notebook_is_not_written_in_it() {
    let texts: [fn() -> View<String>; 2] = [
        || w::entry("abc").on_change(str::to_owned),
        || w::TextViewExt::editable(w::text_view("abc"), true).on_change(str::to_owned),
    ];
    for text in texts {
        let view = move || {
            let pages = [
                w::notebook_tab("a", text().class("it")),
                w::notebook_tab("b", w::label("b")),
            ];
            w::notebook(pages).on_page_changed(|page| page.to_string())
        };
        let sheet = "tab { min-height: 20px; min-width: 20px; }
            .it { background-color: rgb(0, 0, 255); color: transparent; min-width: 40px;
                min-height: 24px; }";
        let (x, y) = blue(&play(sheet, view, &[]).1).expect("the text");
        let second = Do::With(Mods::ALT, keysyms::KEY_2);
        assert_eq!(play(sheet, view, &[Do::Click(x, y), second]).0, ["1"]);
    }
}

/// Mutation check: give the placeholder the room of the icon.
#[test]
fn a_long_placeholder_ends_before_the_icon_that_shows_a_password() {
    use icedtea_ui::widgets::password_entry::PasswordEntryExt;
    let sheet = "entry { background-color: rgb(0, 0, 255); }";
    let with = |placeholder: String| {
        let view = move || {
            let entry = w::password_entry("").on_change(|_| ());
            let entry = PasswordEntryExt::placeholder(entry, &placeholder);
            PasswordEntryExt::show_peek_icon(entry, true).width_request(120)
        };
        play(sheet, view, &[]).1
    };
    let (none, long) = (with(String::new()), with("long ".repeat(20)));
    let column = |frames: &Frames, x: u32| -> Vec<_> {
        (0..SIZE.1).map(|y| frames.pixel(0, x, y)).collect()
    };
    let end = (0..SIZE.0)
        .rfind(|&x| column(&none, x).contains(&Some((0, 0, 255, 255))))
        .expect("the entry");
    let last = (0..SIZE.0).rfind(|&x| column(&none, x) != column(&long, x));
    let last = last.expect("the placeholder");
    assert!((end - 60..end - 22).contains(&last), "{last} of {end}");
}

/// What an about dialog says stays, and of its children one is shown, below it.
///
/// Mutation check: have the dialog's stack take its `box` for a page.
#[test]
fn an_about_dialog_shows_what_it_says_and_a_page() {
    let sheet = "window > box { background-color: rgb(255, 0, 0); min-height: 20px; }
        .it { background-color: rgb(0, 0, 255); min-width: 40px; min-height: 24px; }
        .other { background-color: rgb(0, 255, 0); min-width: 40px; min-height: 24px; }";
    let page = |name: &str| {
        View::new(Kind::Box)
            .prop(PropName::PageName, Prop::Str(Rc::from(name)))
            .key(name)
    };
    let view = move || {
        let shown = if TOLD.get() == 0 { "one" } else { "two" };
        let body = w::about_dialog("Program").prop(PropName::VisibleChild, shown);
        let first = page("one").class("it");
        let first = first.on_pointer_up(|_, _| ());
        View::child(View::child(body, first), page("two").class("other")).height_request(200)
    };
    TOLD.set(0);
    let (x, y) = blue(&play(sheet, view, &[]).1).expect("the page");
    TOLD.set(0);
    let (_, frames) = play(sheet, view, &[Do::Click(x, y)]);
    let frames = &frames;
    let rows = |at: usize, colour: (u8, u8, u8, u8)| {
        let has = move |y: &u32| (0..SIZE.0).any(|x| frames.pixel(at, x, *y) == Some(colour));
        (0..SIZE.1).filter(has).collect::<Vec<_>>()
    };
    let (red, green, blue) = ((255, 0, 0, 255), (0, 255, 0, 255), (0, 0, 255, 255));
    for (at, shown, other) in [(0, blue, green), (1, green, blue)] {
        let (body, page) = (rows(at, red), rows(at, shown));
        assert!(body.len() >= 20 && page.len() >= 24, "in frame {at}");
        assert!(body.last() < page.first(), "in frame {at}");
        assert!(rows(at, other).is_empty(), "in frame {at}");
    }
}

/// Mutation check: have `EntryC` act on a press of any button.
#[test]
fn only_the_left_button_presses_an_entrys_icon_or_moves_its_caret() {
    let view = || {
        let entry = w::EntryExt::icon_left(w::entry("abc"), icon_for("One"));
        let entry = entry.on_change(str::to_owned).on_focus_in("in".to_owned());
        entry
            .on_selected(|side| format!("icon {side}"))
            .width_request(280)
    };
    let y = f64::from(SIZE.1) / 2.0;
    let (icon, text) = (18.0, 200.0);
    let play = |all: &[Do]| play("entry { min-height: 30px; }", view, all).0;
    assert_eq!(play(&[Do::Click(icon, y)]), ["icon 0"]);
    assert_eq!(play(&[Do::RightClick(icon, y)]), [""; 0]);
    let back = Do::Key(keysyms::KEY_BackSpace);
    let at = |last| play(&[TAB, HOME, last, back]);
    assert_eq!(at(Do::Click(text, y)), ["in", "ab"]);
    assert_eq!(at(Do::RightClick(text, y)), ["in"]);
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
/// the flow box capture it.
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
        let (next, back) = if flow { (RIGHT, LEFT) } else { (DOWN, UP) };
        let told = play(ROWS, view, &[TAB, next, next, back]).0;
        assert_eq!(told, ["2", "0"], "flow box: {flow}");
    }
}

/// Tab gets to a row that is not selected, and Space or Return then does what a click on it does.
// Mutation checks: have either do no more than to activate, or Space nothing.
#[test]
fn space_and_return_select_the_row_with_the_focus() {
    for (flow, key) in [
        (false, SPACE),
        (false, RETURN),
        (true, SPACE),
        (true, RETURN),
    ] {
        let view = move || {
            let labels = ["a", "b", "c"].map(w::label);
            let list = if flow {
                let child = |label| View::new(Kind::FlowBoxChild).child(label);
                let all = labels.map(child).into_iter();
                all.fold(View::new(Kind::FlowBox), View::child)
            } else {
                w::list_box(labels.map(w::list_box_row))
            };
            list.on_selected(|i| i)
        };
        let told = play(ROWS, view, &[TAB, TAB, key, TAB, key]).0;
        assert_eq!(told, ["1", "2"], "flow box: {flow}");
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
    assert_eq!(told(ask, &[TAB, RETURN, SPACE]), ["0", "0"], "no default");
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
    // Of a list, it is on the row the keyboard is at.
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

/// The pixels of a frame that are `color` or, at the edge of a letter, most of
/// it over nothing, and the box they are in.
fn inked(frames: &Frames, at: usize, color: (u8, u8, u8)) -> (usize, [u32; 4]) {
    let near = |is: u8, wanted: u8| {
        if wanted == 255 {
            is > 90
        } else {
            is.abs_diff(wanted) < 40
        }
    };
    let is = |x, y| {
        frames
            .pixel(at, x, y)
            .is_some_and(|(r, g, b, _)| near(r, color.0) && near(g, color.1) && near(b, color.2))
    };
    let mut found = (0, [u32::MAX, u32::MAX, 0, 0]);
    for y in 0..SIZE.1 {
        for x in (0..SIZE.0).filter(|&x| is(x, y)) {
            let [left, top, right, bottom] = found.1;
            found.0 += 1;
            found.1 = [left.min(x), top.min(y), right.max(x), bottom.max(y)];
        }
    }
    found
}

const RED: (u8, u8, u8) = (255, 0, 0);

/// Mutation check: have `clear_group` do nothing, or take no notice of the
/// group's name, or not `sync` before a press; or leave out `tick`.
#[test]
fn one_toggle_button_of_a_group_is_on() {
    let sheet = "button { min-width: 20px; min-height: 20px; background-image: none; }
        button:checked { background-color: rgb(255, 0, 0); }";
    let view = || {
        let one = |name, group| {
            let toggle = ToggleButtonExt::on_toggle(w::toggle_button(""), move |on| (name, on));
            ToggleButtonExt::group(toggle, group)
        };
        let all = [
            ToggleButtonExt::active(one('a', "x"), true),
            one('b', "x"),
            one('c', "y"),
            ToggleButtonExt::on_toggle(w::toggle_button(""), |on| ('d', on)),
        ];
        w::box_(Orientation::Vertical, all)
    };
    let steps = [TAB, TAB, SPACE, TAB, SPACE, TAB, SPACE, TAB, SPACE, SPACE];
    let (told, frames) = play(sheet, view, &steps);
    let on = |at| inked(&frames, at, RED).0 / inked(&frames, 0, RED).0;
    assert_eq!([on(0), on(3), on(5), on(7)], [1, 1, 2, 3]);
    // Back at the first, which is off and can be turned on again; once.
    assert_eq!(on(9), 3);
    assert_eq!(inked(&frames, 9, RED).1[1], inked(&frames, 0, RED).1[1]);
    // Whoever is turned off says so too, after the one that did it.
    let expected = [
        ('b', true),
        ('a', false),
        ('c', true),
        ('d', true),
        ('a', true),
        ('b', false),
    ];
    assert_eq!(told, expected.map(|t| format!("{t:?}")));
}

/// Mutation check: have Up and Down go to the child beside, or count the one
/// that is not sensitive as a place to stop.
#[test]
fn up_and_down_go_by_line_in_a_flow_box() {
    let view = || {
        // 0 1 2 / 3 4 5 / 6 7
        let all = (0..8).map(|i| w::label(&i.to_string()));
        let flow = w::FlowBoxExt::max_children_per_line(w::flow_box(all), 3);
        flow.on_selected(|i| i)
    };
    let selected = |keys: &[Do]| told(view, keys).pop().expect("a selection");
    assert_eq!(selected(&[TAB, RIGHT, DOWN]), "4");
    assert_eq!(selected(&[TAB, RIGHT, DOWN, DOWN]), "7");
    assert_eq!(selected(&[TAB, RIGHT, DOWN, DOWN, DOWN]), "7");
    assert_eq!(selected(&[TAB, RIGHT, DOWN, DOWN, UP, UP]), "1");
    // Nothing is under the last of the second line.
    assert_eq!(selected(&[TAB, RIGHT, RIGHT, DOWN, DOWN]), "5");
    let with_gap = move || {
        let mut flow = view();
        let child = flow.children.remove(4).sensitive(false);
        flow.children.insert(4, child);
        flow
    };
    let past = told(with_gap, &[TAB, RIGHT, DOWN]).pop();
    assert_eq!(past.as_deref(), Some("7"));
}

/// A click selects, and a second one soon after it activates. Two that are far apart, or on two of
/// them, are two clicks, and a third one is no double click again.
// Mutation checks: count from the first of three; mind only the time, or only the place.
#[test]
fn a_double_click_activates_in_a_flow_and_in_a_list() {
    #[derive(Clone, Debug, PartialEq)]
    enum Told {
        Selected(usize),
        Activated(usize),
    }
    use Told::{Activated, Selected};
    type Of = fn() -> View<Told>;
    let flow: Of = || {
        let all = (0..3).map(|_| w::label("").width_request(300).height_request(20));
        w::flow_box(all)
    };
    let list: Of = || {
        let all =
            (0..3).map(|_| w::list_box_row(w::label("").width_request(300).height_request(20)));
        w::list_box(all).prop(PropName::ActivateOnSingleClick, false)
    };
    for of in [flow, list] {
        let told = |clicks: &[(f64, u64)]| {
            let log: Rc<RefCell<Vec<Told>>> = Rc::default();
            let sink = Rc::clone(&log);
            let mut steps = vec![ScriptStep::Advance(Duration::from_millis(10))];
            for (y, wait) in clicks {
                steps.push(ScriptStep::Event(InputEvent::PointerEnter {
                    x: 20.0,
                    y: *y,
                    serial: 3,
                    target: SurfaceTarget::Window,
                }));
                steps.extend([true, false].map(|pressed| {
                    ScriptStep::Event(InputEvent::PointerButton {
                        button: BTN_LEFT,
                        pressed,
                        serial: 4,
                        time_ms: 0,
                    })
                }));
                steps.push(ScriptStep::Advance(Duration::from_millis(*wait)));
            }
            App::new(
                (),
                move |(), msg| {
                    sink.borrow_mut().push(msg);
                    Cmd::None
                },
                move |()| {
                    let all = of().valign(Align::Start).halign(Align::Fill);
                    let all = all.on_selected(Selected).on_item_activated(Activated);
                    w::box_(Orientation::Vertical, [all, w::label("").vexpand(true)])
                        .vexpand(true)
                        .halign(Align::Fill)
                },
            )
            .with_sheet(compiled(""))
            .with_fonts(FontDatabase::probe_only())
            .run_offscreen(SIZE, Rc::new(ManualClock::new()), steps)
            .expect("it runs");
            log.take()
        };
        assert_eq!(
            told(&[(10.0, 100), (10.0, 100)]),
            [Selected(0), Activated(0)]
        );
        assert_eq!(told(&[(10.0, 600), (10.0, 100)]), [Selected(0)]);
        assert_eq!(
            told(&[(10.0, 100), (30.0, 100)]),
            [Selected(0), Selected(1)]
        );
        let three = [(30.0, 100), (30.0, 100), (30.0, 100)];
        assert_eq!(told(&three), [Selected(1), Activated(1)]);
    }
}

/// What is selected goes to where the application has it, and away.
// Mutation checks: do nothing with a flow's `selected`; take none for the first.
#[test]
fn an_application_can_move_the_selection_and_take_it_away() {
    type Of = fn() -> View<usize>;
    let flow: Of =
        || w::FlowBoxExt::max_children_per_line(w::flow_box((0..4).map(|_| w::label("a"))), 1);
    let list: Of = || w::list_box((0..4).map(|_| w::list_box_row(w::label("a"))));
    for of in [flow, list] {
        TOLD.set(0);
        let view = move || {
            let wanted = [Some(1), Some(2), None][TOLD.get().min(2)];
            w::StackPagesExt::selected_if_any(of(), wanted).on_selected(|i| i)
        };
        // Down is from where the application has put it, and from there on without a selection.
        assert_eq!(
            told(view, &[TAB, DOWN, DOWN]).first().map(String::as_str),
            Some("2")
        );
    }
}

/// Mutation check: do nothing with a subtitle, or leave its box when it goes.
#[test]
fn a_header_bar_has_a_subtitle_under_the_title() {
    let sheet = "label { color: rgb(0, 0, 255); } .subtitle { color: rgb(255, 0, 0); }
        headerbar { min-height: 60px; } button { min-width: 20px; min-height: 20px; }";
    let bar = |subtitle: &str| {
        let bar = w::HeaderBarExt::title(w::header_bar(), "IIIIII");
        let bar = w::HeaderBarExt::subtitle(bar, subtitle);
        let next = w::button("").on_click(());
        w::box_(Orientation::Vertical, [bar.width_request(280), next])
    };
    TOLD.set(0);
    let changing = move || bar(["", "HHHHHHHHHH", "HH", ""][TOLD.get().min(3)]);
    let (_, frames) = play(sheet, changing, &[TAB, SPACE, SPACE, SPACE]);
    let blue = (0, 0, 255);
    assert_eq!(inked(&frames, 1, RED).0, 0);
    for at in [2, 3] {
        let (ink, [left, top, right, _]) = inked(&frames, at, RED);
        assert!(ink > 8, "after step {at}: {ink}");
        let (_, [title_left, _, title_right, title_bottom]) = inked(&frames, at, blue);
        assert!(top > title_bottom, "after step {at}");
        let (middle, title_middle) = ((left + right) / 2, (title_left + title_right) / 2);
        assert!(middle.abs_diff(title_middle) < 4, "after step {at}");
    }
    assert!(inked(&frames, 2, RED).0 > 2 * inked(&frames, 3, RED).0);
    assert_eq!(changed((&frames, 1), (&frames, 4)), 0);
    // A widget in the title's place has all of it.
    TOLD.set(0);
    let own = move || {
        let subtitle = ["HHHH", "", "HH"][TOLD.get().min(2)];
        let bar = w::HeaderBarExt::subtitle(w::header_bar(), subtitle);
        let bar = w::HeaderBarExt::title_widget(bar, w::label("mine"));
        let next = w::button("").on_click(());
        w::box_(Orientation::Vertical, [bar.width_request(280), next])
    };
    let (_, frames) = play(sheet, own, &[TAB, SPACE, SPACE]);
    let mine = inked(&frames, 0, blue);
    assert!(mine.0 > 8);
    for at in [0, 2, 3] {
        assert_eq!(inked(&frames, at, RED).0, 0, "after step {at}");
        assert_eq!(inked(&frames, at, blue), mine, "after step {at}");
    }
    // It is after what is packed at the start.
    let packed = || {
        let bar = w::PackExt::pack_start(w::header_bar(), w::label("HH").class("subtitle"));
        w::HeaderBarExt::title_widget(bar.width_request(280), w::label("mine"))
    };
    let (_, frames) = play::<()>(sheet, packed, &[]);
    let (_, [_, _, start_right, _]) = inked(&frames, 0, RED);
    let (ink, [title_left, ..]) = inked(&frames, 0, blue);
    assert!(ink > 8 && start_right <= title_left);
}

/// Mutation check: do not draw the icons, or make no room for them, or take a
/// press on the text for one on an icon.
#[test]
fn an_entry_has_its_icons() {
    let sheet = "entry { min-width: 150px; min-height: 30px; color: rgb(255, 0, 0); }";
    let icon = || IconRef::Theme {
        name: Rc::from("window-close-symbolic"),
    };
    let entry = move |left: bool, right: bool| {
        let mut entry = w::entry("II").on_change(str::to_owned);
        if left {
            entry = w::EntryExt::icon_left(entry, icon());
        }
        if right {
            entry = w::EntryExt::icon_right(entry, icon());
        }
        w::EntryExt::on_icon_press(entry, |i| format!("icon {i}"))
    };
    let ink = |left, right, all: &[Do]| {
        let (told, frames) = play(sheet, move || entry(left, right), all);
        let ink = inked(&frames, 0, RED);
        (ink, told)
    };
    let ((plain, [start, _, end, _]), _) = ink(false, false, &[]);
    let ((left, [_, _, with_left, _]), _) = ink(true, false, &[]);
    let ((right, [with_right, _, far, _]), _) = ink(false, true, &[]);
    assert!(left > plain + 20 && right > plain + 20);
    assert_eq!((with_left - end, with_right), (22, start));
    assert!(far > end + 60, "{far} {end}");

    // One no wider than it has to be has room for them, too.
    let narrow = move || {
        let icon = w::EntryExt::icon_right(w::entry("IIIIIIII"), icon());
        w::box_(Orientation::Vertical, [icon.halign(Align::Center)])
    };
    let bare = || {
        let entry = w::entry::<()>("IIIIIIII").halign(Align::Center);
        w::box_(Orientation::Vertical, [entry])
    };
    let sheet_of_text = "entry { color: rgb(255, 0, 0); }";
    let wide = |frames: &Frames| {
        let (_, [left, _, right, _]) = inked(frames, 0, RED);
        right - left
    };
    let with = wide(&play::<()>(sheet_of_text, narrow, &[]).1);
    let without = wide(&play::<()>(sheet_of_text, bare, &[]).1);
    assert!(with > without + 14, "{with} {without}");

    // Where the icons are, and beside the text.
    let y = f64::from(SIZE.1) / 2.0;
    let find = |x: f64| ink(true, true, &[Do::Click(x, y)]).1;
    let across: Vec<_> = (0..SIZE.0)
        .step_by(8)
        .flat_map(|x| find(f64::from(x)))
        .collect();
    let of = |name: &str| across.iter().filter(|told| *told == name).count();
    assert_eq!((of("icon 0"), of("icon 1")), (2, 2), "{across:?}");
    assert_eq!(across.len(), 4);
    let ((_, [first, ..]), _) = ink(true, false, &[]);
    let before_text = f64::from(first) + 21.0;
    let (told, _) = play(
        sheet,
        move || entry(true, false),
        &[Do::Click(before_text, y), Do::Key(keysyms::KEY_Delete)],
    );
    assert_eq!(told, ["I"], "the caret is where the press was");
}

/// Mutation check: draw no tail, or on the wrong side, or under the border.
#[test]
fn a_popover_has_a_tail_to_its_anchor() {
    let sheet = "contents { background-color: rgb(255, 0, 0); border: 1px solid rgb(0, 0, 255);
        min-width: 80px; min-height: 60px; }";
    let show = |position: Option<Position>| {
        let view = move || {
            let popover = w::popover(w::label("")).autohide(false);
            let popover = popover.has_arrow(position.is_some());
            let popover = popover.position(position.unwrap_or(Position::Bottom));
            w::box_(Orientation::Vertical, [popover.halign(Align::Start)])
        };
        let (_, frames) = play::<()>(sheet, view, &[]);
        let (_, [left, top, right, bottom]) = inked(&frames, 0, RED);
        ((right - left, bottom - top), frames)
    };
    let ((width, height), _) = show(None);
    for position in [
        Position::Top,
        Position::Bottom,
        Position::Left,
        Position::Right,
    ] {
        let ((wide, high), frames) = show(Some(position));
        let across = matches!(position, Position::Left | Position::Right);
        let (longer, same) = if across {
            (wide - width, high - height)
        } else {
            (high - height, wide - width)
        };
        assert!((7..=10).contains(&longer), "{position:?}: {longer}");
        assert_eq!(same, 0, "{position:?}");
        // The most of it is the box; the tail is on the other side.
        let (_, [left, top, right, bottom]) = inked(&frames, 0, RED);
        let red = |x, y| {
            let there = frames.pixel(0, x, y);
            there.is_some_and(|(r, g, b, _)| r > 90 && g < 40 && b < 40)
        };
        let (middle_x, middle_y) = ((left + right) / 2, (top + bottom) / 2);
        let (tip, corner) = match position {
            Position::Bottom => ((middle_x, top + 1), (left, top + 1)),
            Position::Top => ((middle_x, bottom - 1), (left, bottom - 1)),
            Position::Left => ((right - 1, middle_y), (right - 1, top)),
            Position::Right => ((left + 1, middle_y), (left + 1, top)),
        };
        assert!(
            red(tip.0, tip.1) && !red(corner.0, corner.1),
            "{position:?}"
        );
        // No line between the two.
        let open = if across {
            (left..=right).all(|x| red(x, middle_y))
        } else {
            (top..=bottom).all(|y| red(middle_x, y))
        };
        assert!(open, "{position:?}");
    }
}

/// Mutation check: draw the theme's own ring.
#[test]
fn the_focus_shows_on_a_selected_row() {
    let light = (BUNDLED_ADWAITA_LIGHT, (0x35, 0x84, 0xe4));
    for (sheet, selection) in [light, (BUNDLED_ADWAITA_DARK, (0x15, 0x53, 0x9e))] {
        for flow in [false, true] {
            let view = move || {
                let all = ["one", "two"].map(w::label);
                let list = if flow {
                    w::flow_box(all)
                } else {
                    w::list_box(all.map(w::list_box_row))
                };
                list.width_request(200)
            };
            let (next, back) = if flow { (RIGHT, LEFT) } else { (DOWN, UP) };
            let (_, frames) = play::<()>(sheet, view, &[TAB, next, back]);
            // White beside the selection: a letter has little of that.
            let is = |x, y, (r, g, b)| frames.pixel(3, x, y) == Some((r, g, b, 255));
            let ring = (0..SIZE.1)
                .flat_map(|y| (1..SIZE.0 - 1).map(move |x| (x, y)))
                .filter(|&(x, y)| is(x, y, (255, 255, 255)))
                .filter(|&(x, y)| y > 0 && (is(x, y - 1, selection) || is(x, y + 1, selection)))
                .count();
            assert!(ring > 40, "flow box: {flow}: {ring}");
        }
    }
}

/// Mutation check: give the menus nothing, or number the items within their
/// menu, or let the bar be as it was with an open menu over it.
#[test]
fn a_menu_bar_opens_its_menus() {
    let view = || {
        let items = |all: &[&str]| w::popover_menu(all.iter().map(|s| w::popover_menu_item(s)));
        let bar =
            w::PopoverMenuBarExt::menu(w::popover_menu_bar([]), "File", items(&["_Open", "_Quit"]));
        let bar = w::PopoverMenuBarExt::menu(bar, "Empty", items(&[]));
        let bar = w::PopoverMenuBarExt::menu(bar, "Edit", items(&["_Copy", "_Paste"]));
        w::box_(Orientation::Vertical, [bar.on_item_activated(|i| i)])
    };
    let keys = |all: &[Do]| told(view, all);
    assert_eq!(keys(&[TAB, SPACE, RETURN]), ["0"]);
    assert_eq!(keys(&[TAB, SPACE, DOWN, RETURN]), ["1"]);
    assert_eq!(keys(&[TAB, SPACE, DOWN, DOWN, UP, RETURN]), ["0"]);
    assert_eq!(keys(&[TAB, SPACE, RIGHT, RIGHT, DOWN, RETURN]), ["3"]);
    assert_eq!(keys(&[TAB, SPACE, LEFT, RETURN]), ["2"]);
    assert_eq!(keys(&[TAB, SPACE, RIGHT, RETURN, DOWN, RETURN]), [""; 0]);
    assert_eq!(keys(&[TAB, SPACE, LEFT, Do::Key(keysyms::KEY_p)]), ["3"]);
    assert_eq!(
        keys(&[TAB, SPACE, ESCAPE, Do::Key(keysyms::KEY_o)]),
        [""; 0]
    );

    let one = || {
        let items = w::popover_menu(["a", "b"].map(w::popover_menu_item));
        w::PopoverMenuBarExt::menu(w::popover_menu_bar([]), "One", items).on_item_activated(|i| i)
    };
    assert_eq!(told(one, &[TAB, SPACE, RIGHT, LEFT, RETURN]), ["0"]);

    // The menu shows under its title, and is gone after.
    let sheet = "label { color: rgb(255, 0, 0); }";
    let (_, frames) = play(sheet, view, &[TAB, SPACE, RETURN]);
    let (closed, [.., bottom]) = inked(&frames, 1, RED);
    let (open, [_, _, _, below]) = inked(&frames, 2, RED);
    assert!(open > closed + 20 && below > bottom + 10);
    assert_eq!(changed((&frames, 0), (&frames, 3)), 0);

    // By pointer: the title, then an item.
    let (x, y) = {
        let (_, [left, top, ..]) = inked(&frames, 1, RED);
        (f64::from(left) + 2.0, f64::from(top) + 2.0)
    };
    let press = Do::Click(x, y);
    let (told, frames) = play(sheet, view, &[press]);
    assert_eq!(told, [""; 0]);
    let (_, [_, top, _, bottom]) = inked(&frames, 1, RED);
    let hits: Vec<_> = (top..bottom)
        .step_by(4)
        .flat_map(|at| play(sheet, view, &[press, Do::Click(x, f64::from(at))]).0)
        .collect();
    assert!(
        hits.contains(&"0".to_owned()) && hits.contains(&"1".to_owned()),
        "{hits:?}"
    );
    assert!(hits.is_sorted());
}

/// A list of more items than fit is no higher than the limit, and the row the
/// keyboard is at is in view, whatever the drop-down is in.
///
/// Mutation check: have `DropDownC` leave out the limit, or the scrolling of its
/// list.
#[test]
fn a_long_drop_down_scrolls_to_where_the_keyboard_is() {
    let sheet = "dropdown button { min-height: 20px; min-width: 60px; }
        dropdown popover { background-color: rgb(0, 0, 255); }
        dropdown popover row { min-height: 26px; margin: 0 8px; }
        dropdown popover row:selected { background-color: rgb(255, 0, 0); }";
    let names: Vec<String> = (0..40).map(|i| format!("Mode {i}")).collect();
    let list = move || {
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        w::drop_down(&names).on_selected(|i| i).valign(Align::Start)
    };
    let steps = [TAB, SPACE, END, UP, UP, HOME, DOWN, END, RETURN];
    // At the top of a window, and at the bottom of a page.
    let alone = {
        let list = list.clone();
        move || {
            let rest = w::label("").height_request(230);
            w::box_(Orientation::Vertical, [list(), rest])
        }
    };
    let below = move || {
        let room = w::label("").height_request(180);
        let more = w::label("").height_request(900);
        let page = w::box_(Orientation::Vertical, [room, list(), more]);
        w::scrolled_window(page)
            .width_request(300)
            .height_request(260)
    };
    let boxed = |frames: &Frames, at: usize, color| {
        let rows = (0..SIZE.1).filter(|&y| {
            let row = (0..SIZE.0).filter(|&x| frames.pixel(at, x, y) == Some(color));
            row.count() > 10
        });
        rows.count() as u32
    };
    let check = |(told, frames): (Vec<String>, Frames), whole: bool| {
        assert_eq!(told, ["39"]);
        for at in 2..=8 {
            let selected = boxed(&frames, at, (255, 0, 0, 255));
            assert!(selected > 24, "{selected} of the row after step {at}");
            let list = boxed(&frames, at, (0, 0, 255, 255));
            assert!(list <= 240, "{list} high after step {at}");
            assert!(!whole || list > 180, "{list} high after step {at}");
        }
    };
    check(play(sheet, alone, &steps), true);
    check(play(sheet, below, &steps), false);
}

/// Mutation check: have `DropDownC` give its rows what is outside the list.
#[test]
fn a_row_scrolled_away_is_not_under_the_search_field() {
    let sheet = "dropdown button { min-height: 20px; min-width: 60px; }
        dropdown popover entry { min-height: 40px; min-width: 60px;
            background-color: rgb(0, 0, 255); }
        dropdown popover row { min-height: 26px; }";
    let view = || {
        let names: Vec<String> = (0..40).map(|i| format!("Mode {i}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let list = w::drop_down(&names).on_selected(|i| i);
        let list = w::DropDownExt::enable_search(list, true).valign(Align::Start);
        w::box_(Orientation::Vertical, [list])
    };
    let steps = [TAB, SPACE, END];
    let field = |frames: &Frames, at: usize| {
        let mut all = (0..SIZE.1).flat_map(|y| (0..SIZE.0).map(move |x| (x, y)));
        all.find(|&(x, y)| frames.pixel(at, x, y) == Some((0, 0, 255, 255)))
    };
    let (x, y) = field(&play(sheet, view, &steps).1, 3).expect("the field");
    let click = Do::Click(f64::from(x) + 10.0, f64::from(y) + 15.0);
    let (told, frames) = play(sheet, view, &[&steps[..], &[click]].concat());
    assert!(told.is_empty(), "{told:?}");
    assert!(field(&frames, 4).is_some(), "it is open still");
}

/// Mutation check: have `AlertDialogC` not take `ActivateDefault`, or take it
/// for the first button where there is no default one; or have one of these keep
/// a Return it does nothing with.
#[test]
fn return_in_an_entry_answers_an_alert_dialog() {
    use icedtea_ui::widgets::alert_dialog::AlertDialogExt;
    let sheet = "button { min-height: 20px; }
        .it { background-color: rgb(0, 0, 255); color: transparent; min-width: 40px;
            min-height: 24px; }";
    let answered = |first: fn() -> View<usize>, default: Option<usize>| {
        let view = move || {
            let dialog = w::alert_dialog("Name?").buttons(["Cancel", "OK"]);
            let dialog = match default {
                Some(default) => dialog.default_button(default),
                None => dialog,
            };
            View::child(dialog, first().class("it")).on_response(|at| at)
        };
        let (x, y) = blue(&play(sheet, view, &[]).1).expect("the entry");
        play(sheet, view, &[Do::Click(x, y), RETURN]).0
    };
    let all: [fn() -> View<usize>; 4] = [
        || w::entry("abc"),
        || w::search_entry(""),
        || w::password_entry("abc"),
        || w::spin_button(1.0, 0.0, 9.0),
    ];
    for first in all {
        assert_eq!(answered(first, Some(1)), ["1"]);
        assert_eq!(answered(first, None), [""; 0]);
    }
    let used = || w::entry("abc").on_activate(9);
    assert_eq!(answered(used, Some(1)), ["9"], "it has its own use for it");
    let used = || w::EntryExt::editable(w::entry("abc").on_activate(9), false);
    assert_eq!(answered(used, Some(1)), ["9"], "to read as well");
    let read_only = || w::EntryExt::editable(w::entry("abc"), false);
    assert_eq!(answered(read_only, Some(1)), ["1"]);
    // One line more is what it is for in a text view.
    let lines = || w::text_view("").on_change(|text| 100 + text.matches('\n').count());
    assert_eq!(answered(lines, Some(1)), ["101"]);
    let read_only = || w::TextViewExt::editable(w::text_view("abc"), false);
    assert_eq!(answered(read_only, Some(1)), ["1"]);
}

/// Mutation check: have a window, or an alert dialog, pass on a Return it has
/// nothing to do with.
#[test]
fn return_in_a_dialog_is_not_for_the_one_around_it() {
    use icedtea_ui::widgets::alert_dialog::AlertDialogExt;
    let sheet = "button { min-height: 20px; }
        .it { background-color: rgb(0, 0, 255); color: transparent; min-width: 40px;
            min-height: 24px; }";
    for (default, want) in [(None, &[][..]), (Some(1), &["11"])] {
        let view = move || {
            let inner = w::alert_dialog("In").buttons(["Cancel", "OK"]);
            let inner = match default {
                Some(default) => inner.default_button(default),
                None => inner,
            };
            let inner = View::child(inner, w::entry("abc").class("it"));
            let outer = w::alert_dialog("Out").buttons(["Cancel", "OK"]);
            let outer = outer.default_button(1).on_response(|at| at);
            View::child(outer, inner.on_response(|at| 10 + at))
        };
        let (x, y) = blue(&play(sheet, view, &[]).1).expect("the entry");
        assert_eq!(play(sheet, view, &[Do::Click(x, y), RETURN]).0, want);
    }
}

/// Mutation check: send the key of a widget that was disabled to what it is in.
#[test]
fn return_in_a_disabled_entry_answers_nothing() {
    use icedtea_ui::widgets::alert_dialog::AlertDialogExt;
    let sheet = "button { min-height: 20px; }
        .it { background-color: rgb(0, 0, 255); color: transparent; min-width: 40px;
            min-height: 24px; }";
    let view = || {
        let entry = w::entry("").on_change(|text| 100 + text.len());
        let entry = entry.class("it").sensitive(TOLD.get() == 0);
        let dialog = w::alert_dialog("Name?").buttons(["Cancel", "OK"]);
        View::child(dialog, entry).on_response(|at| at)
    };
    TOLD.set(0);
    let (x, y) = blue(&play(sheet, view, &[]).1).expect("the entry");
    let typed = Do::With(Mods::NUM, keysyms::KEY_x);
    let all = [Do::Click(x, y), typed, RETURN, SPACE];
    assert_eq!(play(sheet, view, &all).0, ["101"]);
}

/// Every shortcut with a letter in it, with each of the locks on and `Shift` held
/// or not.
///
/// Mutation check: compare the keysym itself, or `effective_mods`' `Shift`.
#[test]
fn shortcuts_work_with_the_locks_on() {
    use w::ListBoxExt;
    let ctrl = |letter: u8, shift: bool, locks: Mods| {
        let big = shift != locks.contains(Mods::CAPS);
        let letter = if big {
            letter.to_ascii_uppercase()
        } else {
            letter
        };
        let shift = if shift { Mods::SHIFT } else { Mods::empty() };
        Do::With(Mods::CTRL | shift | locks, u32::from(letter))
    };
    let x = Do::With(Mods::NUM, keysyms::KEY_x);
    let entry = || w::entry("abc").on_change(str::to_owned);
    let text = || w::text_view("abc").on_change(str::to_owned);
    for locks in [Mods::empty(), Mods::CAPS, Mods::NUM, Mods::CAPS | Mods::NUM] {
        let plain = |letter| ctrl(letter, false, locks);
        let shifted = |letter| ctrl(letter, true, locks);
        let all = plain(b'a');
        assert_eq!(told(entry, &[TAB, all, x]), ["x"], "{locks:?}");
        assert_eq!(told(entry, &[TAB, all, shifted(b'a'), x]), ["abcx"]);
        assert_eq!(told(entry, &[TAB, all, plain(b'x')]), [""]);
        assert_eq!(told(text, &[TAB, all, x]), ["x"], "{locks:?}");
        for again in [plain(b'y'), shifted(b'z')] {
            let keys = [TAB, all, x, plain(b'z'), again];
            assert_eq!(told(entry, &keys), ["x", "abc", "x"], "{locks:?}");
            assert_eq!(told(text, &keys), ["x", "abc", "x"], "{locks:?}");
        }
        let lists: [fn() -> View<usize>; 5] = [
            || w::list_view(items(3), rows()),
            || w::grid_view(items(3), rows()),
            || w::column_view(items(3), [w::column_view_column("Name", rows())]),
            || w::list_box((0..3).map(|_| w::list_box_row(w::label("a")))),
            || w::flow_box((0..3).map(|_| w::label("a"))),
        ];
        for (at, list) in lists.into_iter().enumerate() {
            let list = move || {
                list()
                    .selection_mode(SelectionMode::Multiple)
                    .on_selected(|i| i)
            };
            assert_eq!(told(list, &[TAB, all]), ["0"], "{at}, {locks:?}");
            assert_eq!(told(list, &[TAB, shifted(b'a')]), [""; 0], "{at}");
        }
    }
}

/// Mutation check: write the text out with every value the model gives back, or
/// never, or only on one of Return and leaving; or keep it for another value, or
/// not for one that reads the same.
#[test]
fn a_number_can_be_typed_into_a_spin_button() {
    use icedtea_ui::widgets::spin_button::SpinButtonExt;
    thread_local! {
        static HELD: std::cell::Cell<f64> = const { std::cell::Cell::new(1.0) };
    }
    let view = || {
        let spin = w::spin_button(HELD.get(), 0.5, 4.0).step(0.25);
        let spin = SpinButtonExt::digits(spin, 2);
        let spin = spin.on_value_changed(|value| {
            // One that this application does not take.
            HELD.set(match value {
                3.0 => 2.0,
                // It keeps what reads the same.
                1.254 => 1.25,
                value => value,
            });
            value
        });
        let other = w::button("").on_click(0.0);
        w::box_(Orientation::Vertical, [spin, other])
    };
    let sheet = "button { min-height: 20px; }";
    let run = |start: f64, all: &[Do]| {
        HELD.set(start);
        play(sheet, view, all)
    };
    let typed = |text: &str| -> Vec<Do> {
        let keys = text.chars().map(|c| Do::With(Mods::NUM, u32::from(c)));
        [Do::With(Mods::CTRL, keysyms::KEY_a)]
            .into_iter()
            .chain(keys)
            .collect()
    };
    let with = |text: &str, then: Do| [vec![TAB], typed(text), vec![then]].concat();
    let (_, frames) = run(1.0, &with("3", END));
    let (_, want) = run(2.0, &[TAB]);
    let shown = changed((&frames, 3), (&want, 1));
    assert_eq!(
        shown, 0,
        "another value than the typed one is shown at once"
    );
    let (_, frames) = run(1.0, &with("1.254", RETURN));
    let (_, want) = run(1.25, &[TAB]);
    assert!(changed((&frames, 7), (&want, 1)) > 0, "it stays as typed");
    assert_eq!(changed((&frames, 8), (&want, 1)), 0, "until it is entered");
    // Each typed, and how it ends.
    for (text, values, end) in [
        ("1.25", &["1.2", "1.25"][..], 1.25),
        ("0.75", &["0.5", "0.7", "0.75"], 0.75),
        ("2", &["2.0"], 2.0),
        ("x", &[], 1.0),
        ("9", &["4.0"], 4.0),
    ] {
        for then in [RETURN, UP] {
            let (told, frames) = run(1.0, &with(text, then));
            assert_eq!(told[..values.len()], *values, "{text}");
            if matches!(then, Do::Key(keysyms::KEY_Return)) {
                assert_eq!(told.len(), values.len(), "{text}");
                let (_, want) = run(end, &[TAB]);
                let at = text.len() + 3;
                assert_eq!(changed((&frames, at), (&want, 1)), 0, "{text}, written out");
                if text == "9" {
                    assert!(changed((&frames, at - 1), (&want, 1)) > 0, "until then");
                }
            } else if end < 4.0 {
                assert_eq!(told.last(), Some(&format!("{:?}", end + 0.25)), "{text}");
                let (_, want) = run(end + 0.25, &[TAB]);
                let at = text.len() + 3;
                assert_eq!(changed((&frames, at), (&want, 1)), 0, "{text}, and up");
            }
        }
        let (_, frames) = run(1.0, &with(text, TAB));
        let (_, want) = run(end, &[TAB, TAB]);
        let at = text.len() + 3;
        assert_eq!(changed((&frames, at), (&want, 2)), 0, "{text}, and left");
    }
    // What is written out is the value, and a value that was not typed stays.
    for then in [RETURN, TAB] {
        let (told, _) = run(1.0, &with("1.256", then));
        assert_eq!(told, ["1.2", "1.25", "1.256", "1.26"]);
        assert_eq!(run(4.0 / 3.0, &[TAB, then]).0, [""; 0]);
        assert_eq!(run(4.0 / 3.0, &with("x", then)).0, [""; 0], "no number");
    }
}

/// Mutation check: keep the tabs in the order they first came in, or a page of
/// a tab that is gone, or the place of the selected tab.
#[test]
fn a_notebooks_tabs_and_pages_stay_together() {
    let sheet = "tab, button { min-width: 40px; min-height: 30px; }
        tab.a:checked, button.a { background-color: rgb(255, 0, 0); }
        tab.b:checked, button.b { background-color: rgb(0, 255, 0); }
        tab.c:checked, button.c { background-color: rgb(0, 0, 255); }";
    TOLD.set(0);
    let view = || {
        let order = ["ab", "ba", "cba", "cb", "b"][TOLD.get().min(4)];
        let tab = |name: char| {
            let name = name.to_string();
            let page = w::button("").class(&name);
            w::notebook_tab("", page).class(&name).key(&*name)
        };
        w::notebook(order.chars().map(tab)).on_page_changed(|page| page)
    };
    let (told, frames) = play(sheet, view, &[TAB, RIGHT, RIGHT, LEFT, LEFT]);
    assert_eq!(told, ["1", "1", "1", "0"]);
    let shown = |at: usize| -> Vec<char> {
        let all = [
            ('a', (255, 0, 0, 255)),
            ('b', (0, 255, 0, 255)),
            ('c', (0, 0, 255, 255)),
        ];
        let there = all.into_iter().filter(|(_, color)| {
            (0..SIZE.1).any(|y| (0..SIZE.0).any(|x| frames.pixel(at, x, y) == Some(*color)))
        });
        there.map(|(name, _)| name).collect()
    };
    let all: Vec<_> = (0..6).map(shown).collect();
    assert_eq!(all, [['a'], ['a'], ['b'], ['a'], ['b'], ['b']]);
}

/// Mutation check: ask for the page among the tabs there were before.
#[test]
fn a_notebook_can_be_told_to_show_a_tab_it_just_got() {
    let sheet = "tab { min-width: 40px; min-height: 30px; }
        button { min-width: 40px; min-height: 30px; background-color: rgb(0, 0, 255); }";
    let view = || {
        let now = TOLD.get() > 0;
        let pages = (0..if now { 3usize } else { 2 }).map(move |at| {
            let shown = at == if now { 2 } else { 1 };
            let page = if shown { w::button("") } else { w::label("a") };
            w::notebook_tab("", page).key(at)
        });
        let page = if now { 2i64 } else { 1 };
        w::NotebookExt::page(w::notebook(pages), page).on_page_changed(|page| page)
    };
    TOLD.set(0);
    let (told, frames) = play(sheet, view, &[TAB, LEFT]);
    assert_eq!(told, ["0"]);
    assert!(blue(&frames).is_some(), "the second of two at first");
    let last = |x, y| frames.pixel(2, x, y) == Some((0, 0, 255, 255));
    assert!((0..SIZE.1).any(|y| (0..SIZE.0).any(|x| last(x, y))));
}

/// The three kinds of a field, for a text of one line.
const FIELDS: [fn(&str) -> View<String>; 3] = [
    |text| w::entry(text).on_change(str::to_owned),
    |text| w::search_entry(text).on_change(str::to_owned),
    |text| w::password_entry(text).on_change(str::to_owned),
];

/// Do `all` to a field that is `width` wide, both by the number of messages, and see where its
/// caret is, after each.
fn carets(
    field: fn(&str) -> View<String>,
    text: fn(usize) -> String,
    width: fn(usize) -> i32,
    all: &[Do],
) -> (Vec<String>, Vec<Option<u32>>, Frames) {
    TOLD.set(0);
    let sheet = "entry, textview, editablelabel { min-width: 0; min-height: 30px;
        color: rgb(255, 0, 0); }";
    let view = move || {
        let field = field(&text(TOLD.get())).hexpand(true);
        let beside = SIZE.0.cast_signed() - width(TOLD.get());
        let beside = w::box_(Orientation::Vertical, []).width_request(beside);
        let field = field.halign(Align::Fill).valign(Align::Center);
        w::box_(Orientation::Horizontal, [field, beside]).halign(Align::Fill)
    };
    let (told, frames) = play(sheet, view, all);
    let is_red = |frame, x, y| frames.pixel(frame, x, y).is_some_and(|p| p.0 > 100);
    // Nothing of the text is as high.
    let is_caret = |frame, x| (0..SIZE.1).filter(|y| is_red(frame, x, *y)).count() > 12;
    let all = 0..=all.len();
    let carets = all.map(|frame| (0..SIZE.0).find(|x| is_caret(frame, *x)));
    let carets = carets.collect();
    (told, carets, frames)
}

/// A text that is longer than its field is moved, for the caret to be in there, whatever that is
/// moved by; and what is clicked is where it is seen.
// Mutation checks, in `TextEditState`: never move it; do not go back with the caret; click
// without the offset; paint the selection without it; keep it without the focus.
#[test]
fn the_caret_of_a_long_text_is_in_its_field() {
    const X: Do = Do::With(Mods::SHIFT, keysyms::KEY_x);
    const SELECT: Do = Do::With(Mods::SHIFT, keysyms::KEY_Left);
    let long = |_| format!("W{}", ".".repeat(60));
    for (kind, field) in FIELDS.into_iter().enumerate() {
        let all = [
            TAB, HOME, END, LEFT, LEFT, LEFT, END, SELECT, SELECT, SELECT, END, X,
        ];
        let (told, carets, frames) = carets(field, long, |_| 100, &all);
        assert_eq!(carets[0], None, "{kind}");
        let at: Vec<u32> = carets[1..].iter().map(|x| x.expect("a caret")).collect();
        let [first, home, end, a, b, c, ..] = at[..] else {
            panic!("{kind}: {at:?}");
        };
        assert!((90..=100).contains(&first), "{kind}: {at:?}");
        assert!(home <= 1, "{kind}: {at:?}");
        assert!((90..=100).contains(&end), "{kind}: {at:?}");
        assert!(end > a && a > b && b > c && c > 60, "{kind}: {at:?}");
        assert!((90..=100).contains(&at[11]), "{kind}: {at:?}");
        assert!(told[0].ends_with(".x"), "{kind}: {told:?}");
        // What it shows without the focus is its start.
        assert!(changed((&frames, 0), (&frames, 2)) <= 40, "{kind}");
        assert!(changed((&frames, 0), (&frames, 3)) > 40, "{kind}");
        // Selected is what the caret has gone over.
        let differs = |x: &u32| {
            (0..SIZE.1).any(|y| {
                let is = |frame| frames.pixel(frame, *x, y);
                is(6) != is(10)
            })
        };
        let selected: Vec<u32> = (0..SIZE.0).filter(differs).collect();
        let (Some(from), Some(to)) = (selected.first(), selected.last()) else {
            panic!("{kind}: nothing is selected");
        };
        assert!(
            from.abs_diff(c) <= 1 && to.abs_diff(end) <= 1,
            "{kind}: {selected:?}"
        );

        let (told, carets, _) =
            self::carets(field, long, |_| 100, &[TAB, Do::Click(40.0, 130.0), X]);
        let clicked = carets[2].expect("a caret");
        assert!(clicked.abs_diff(40) <= 5, "{kind}: {carets:?}");
        let typed = told[0].find('x').expect("typed");
        assert!((25..61).contains(&typed), "{kind}: {told:?}");
    }
}

/// While something is composed the caret is where the input method has it in that, or nowhere, and
/// it is seen also if that is wider than the field.
// Mutation checks: leave it before what is composed; show it at -1; go by the letters of what is
// hidden; do not mark anything; do not move the line for it; do not clip it.
#[test]
fn the_caret_is_in_what_is_composed() {
    const WORD: &str = "\u{e4}bcdef";
    let [entry, search, password] = FIELDS;
    let view = |text: &str| w::text_view(text).on_change(str::to_owned);
    let label = |text: &str| w::editable_label(text).on_change(str::to_owned);
    for (kind, field) in [entry, search, password, view, label]
        .into_iter()
        .enumerate()
    {
        let starts: &[Do] = if kind == 4 { &[TAB, RETURN] } else { &[TAB] };
        let end = i32::try_from(WORD.len()).expect("short");
        let all = [
            Do::Compose(WORD, 0, 0),
            Do::Compose(WORD, 2, 2),
            // In the middle of a letter is before it.
            Do::Compose(WORD, 1, 1),
            Do::Compose(WORD, end, end),
            Do::Compose(WORD, -1, -1),
            Do::Compose(WORD, 0, end),
            Do::Compose("", 0, 0),
        ];
        let all = [starts, &all].concat();
        let (_, at, frames) = carets(field, |_| "ab".into(), |_| 150, &all);
        let first = starts.len();
        let at = &at[first..];
        assert!(at[0].is_some(), "{kind}: {at:?}");
        assert_eq!(at[1], at[0], "{kind}: {at:?}");
        assert!(at[2] > at[1], "{kind}: {at:?}");
        assert_eq!(at[3], at[1], "{kind}: {at:?}");
        let (second, last) = (at[2].expect("a caret"), at[4].expect("a caret"));
        assert!(last > second + 20, "{kind}: {at:?}");
        assert_eq!(at[5], None, "{kind}: {at:?}");
        assert_eq!(at[7], at[0], "{kind}: {at:?}");
        // All of it is marked, and only the caret and that are other than before.
        let marked = changed((&frames, first + 1), (&frames, first + 6));
        assert!(marked > 200, "{kind}: {marked}");
        assert_eq!(changed((&frames, first), (&frames, first + 7)), 0, "{kind}");
    }

    const LONG: &str = "wwwwwwwwwwwwwwwwwwww";
    for (kind, field) in [entry, search, password, view].into_iter().enumerate() {
        let all = [TAB, Do::Compose(LONG, 20, 20), Do::Compose(LONG, 0, 0)];
        let (_, at, frames) = carets(field, |_| "ab".into(), |_| 60, &all);
        let (end, begin) = (at[2].expect("a caret"), at[3].expect("a caret"));
        assert!((50..=60).contains(&end), "{kind}: {at:?}");
        assert!(begin <= 25, "{kind}: {at:?}");
        // It does not go on over what is beside the field, which is bare.
        let bare = frames.pixel(3, 200, 130);
        let mut beside = (0..SIZE.1).flat_map(|y| (62..SIZE.0).map(move |x| (x, y)));
        let over = beside.find(|&(x, y)| frames.pixel(3, x, y) != bare);
        assert_eq!(over, None, "{kind}");
    }
}

/// A text view is moved for what is composed in it, and is where it was once that is over; and what
/// is clicked is where it is seen.
// Mutation checks, in `TextViewC`: do not move it; paint the selection without the offset; keep
// that; click without it.
#[test]
fn a_text_view_shows_what_is_composed_after_a_long_line() {
    const X: Do = Do::With(Mods::SHIFT, keysyms::KEY_x);
    const SELECT: Do = Do::With(Mods::SHIFT, keysyms::KEY_Left);
    let view = |text: &str| w::text_view(text).on_change(str::to_owned);
    let long = |_| "w".repeat(8);
    let mut all = [
        TAB,
        END,
        LEFT,
        Do::Compose("eeeeeeee", 8, 8),
        Do::Compose("eeeeeeee", 0, 0),
        Do::Compose("", 0, 0),
        Do::Compose("eeeeeeee", 8, 8),
        Do::Click(4.0, 130.0),
        X,
    ];
    let (told, at, frames) = carets(view, long, |_| 100, &all);
    let [before, end, begin, over] = [3, 4, 5, 6].map(|frame| at[frame].expect("a caret"));
    assert!((90..=100).contains(&end), "{at:?}");
    assert!(begin < before && begin > 10, "{at:?}");
    assert_eq!(over, before, "{at:?}");
    assert_eq!(changed((&frames, 3), (&frames, 6)), 0);
    let typed = told[0].find('x').expect("typed");
    assert!((1..8).contains(&typed), "{told:?}");

    // What is selected moves along. It is as high as a caret, and first there at the end of
    // what is composed: the caret itself is further on.
    all[2] = SELECT;
    let at = carets(view, long, |_| 100, &all).1;
    assert_eq!(at[3], Some(before), "{at:?}");
    let selected = at[4].expect("a selection");
    assert!(selected.abs_diff(begin) <= 1, "{at:?} for {begin}");
}

/// What is composed shows also in a text view that is as small as it can be, and stays in there.
// Mutation check: have it only as wide as a caret.
#[test]
fn an_empty_text_view_has_room_for_what_is_composed() {
    let view = || {
        let text = w::text_view("").on_change(str::to_owned);
        let text = text.halign(Align::Start).valign(Align::Center);
        w::box_(Orientation::Horizontal, [text]).halign(Align::Start)
    };
    let sheet = "textview { color: rgb(255, 0, 0); }";
    let all = [
        TAB,
        Do::Compose("ee", 2, 2),
        Do::Compose("eeeeeeeeeeee", 12, 12),
    ];
    let (_, frames) = play(sheet, view, &all);
    let inked = |frame| {
        let is_red = |x, y| frames.pixel(frame, x, y).is_some_and(|p| p.0 > 100);
        (0..SIZE.0)
            .filter(|x| (0..SIZE.1).any(|y| is_red(*x, y)))
            .collect::<Vec<_>>()
    };
    assert_eq!(inked(1).len(), 1, "the caret");
    let (short, long) = (inked(2), inked(3));
    assert!(short.len() > 8, "{short:?}");
    assert!(long.len() > 30 && long.last() <= Some(&48), "{long:?}");
}

/// The keypad moves it as well, without Num Lock.
// Mutation checks: go by the keysym as it is; do so where the text is only read.
#[test]
fn the_caret_goes_by_the_keypad() {
    let long = |_| format!("W{}", ".".repeat(9));
    let all = [
        (LEFT, keysyms::KEY_KP_Left),
        (HOME, keysyms::KEY_KP_Home),
        (RIGHT, keysyms::KEY_KP_Right),
        (END, keysyms::KEY_KP_End),
    ];
    let same = |field, all: &[(Do, u32)]| {
        let plain: Vec<_> = all.iter().map(|(plain, _)| *plain).collect();
        let keypad: Vec<_> = all.iter().map(|(_, keypad)| Do::Key(*keypad)).collect();
        let of = |keys: &[Do]| carets(field, long, |_| 100, &[&[TAB], keys].concat()).1;
        let expected = of(&plain);
        assert!(expected[1..].windows(2).all(|it| it[0] != it[1]), "control");
        assert_eq!(of(&keypad), expected);
    };
    for field in FIELDS {
        same(field, &all);
    }
    // It has only these two.
    same(
        |text| w::EntryExt::editable(w::entry(text), false),
        &[all[0], all[0], all[2]],
    );
}

/// Each key of `keys` does something, and the one of the keypad without Num Lock does the same.
/// `first` comes before, and `then` after if it takes that to see it.
fn goes_by_the_keypad<Msg: Clone + Debug + 'static>(
    what: &str,
    view: impl Fn() -> View<Msg> + Copy + 'static,
    first: &[Do],
    keys: &[Do],
    then: &[Do],
) {
    let on_keypad = |sym| match sym {
        keysyms::KEY_Left => keysyms::KEY_KP_Left,
        keysyms::KEY_Right => keysyms::KEY_KP_Right,
        keysyms::KEY_Up => keysyms::KEY_KP_Up,
        keysyms::KEY_Down => keysyms::KEY_KP_Down,
        keysyms::KEY_Home => keysyms::KEY_KP_Home,
        keysyms::KEY_End => keysyms::KEY_KP_End,
        keysyms::KEY_Prior => keysyms::KEY_KP_Prior,
        keysyms::KEY_Next => keysyms::KEY_KP_Next,
        keysyms::KEY_Insert => keysyms::KEY_KP_Insert,
        other => panic!("{other:#x} is not on the keypad"),
    };
    let keypad = keys.iter().map(|key| match *key {
        Do::Key(sym) => Do::Key(on_keypad(sym)),
        Do::With(mods, sym) => Do::With(mods, on_keypad(sym)),
        _ => panic!("no key"),
    });
    let keypad: Vec<_> = keypad.collect();
    let sheet = "label { color: rgb(255, 0, 0); }
        separator { min-width: 5px; min-height: 5px; background-color: rgb(255, 0, 0); }";
    let run = |keys: &[Do]| {
        let all = [&[TAB], first, keys, then].concat();
        let (told, frames) = play(sheet, view, &all);
        (told, frames, all.len())
    };
    let is_same = |a: &(Vec<String>, Frames, usize), b: &(Vec<String>, Frames, usize)| {
        a.0 == b.0 && changed((&a.1, a.2), (&b.1, b.2)) == 0
    };
    let mut before = run(&[]);
    for n in 1..=keys.len() {
        let plain = run(&keys[..n]);
        assert!(!is_same(&plain, &before), "{what}: key {n} does nothing");
        let got = run(&keypad[..n]);
        assert!(
            is_same(&got, &plain),
            "{what}: {:?}, not {:?}",
            got.0,
            plain.0
        );
        before = plain;
    }
}

/// In a pop-up a key that nobody has a use for moves the focus.
// Mutation check: have one of them go by the keysym as it is.
#[test]
fn what_has_the_keyboard_goes_by_the_keypad() {
    const PAGE_UP: Do = Do::Key(keysyms::KEY_Prior);
    const PAGE_DOWN: Do = Do::Key(keysyms::KEY_Next);
    let ctrl = |sym| Do::With(Mods::CTRL, sym);

    let spin = || w::spin_button(50.0, 0.0, 100.0).on_value_changed(|value| value);
    goes_by_the_keypad("spin", spin, &[], &[UP, PAGE_UP, DOWN, PAGE_DOWN], &[]);

    let list = || {
        let names: Vec<String> = (0..40).map(|i| format!("Mode {i}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        w::drop_down(&names).on_selected(|i| i)
    };
    let keys = [DOWN, UP, END, HOME, PAGE_DOWN, PAGE_UP];
    goes_by_the_keypad("list", list, &[SPACE], &keys, &[RETURN]);

    let paned = || -> View<()> {
        let paned = w::paned(Orientation::Horizontal, w::label("a"), w::label("b"));
        let paned = w::PanedExt::position(paned, 90);
        paned.width_request(300).height_request(260)
    };
    let keys = [ctrl(keysyms::KEY_Right), LEFT, DOWN, UP, END, HOME];
    goes_by_the_keypad("paned", paned, &[], &keys, &[]);

    let notebook = || {
        let pages = ["a", "b", "c"].map(|it| w::notebook_tab(it, w::label(it)));
        w::notebook(pages).on_page_changed(|page| page)
    };
    let (next, prior) = (ctrl(keysyms::KEY_Next), ctrl(keysyms::KEY_Prior));
    goes_by_the_keypad("notebook", notebook, &[], &[RIGHT, LEFT, next, prior], &[]);

    let items = || w::popover_menu(["a", "b", "c"].map(w::popover_menu_item));
    let menu = move || items().on_item_activated(|i| i);
    goes_by_the_keypad("menu", menu, &[], &[DOWN, DOWN, UP], &[RETURN]);
    let bar = move || {
        let bar = w::PopoverMenuBarExt::menu(w::popover_menu_bar([]), "One", items());
        w::PopoverMenuBarExt::menu(bar, "Two", items()).on_item_activated(|i| i)
    };
    goes_by_the_keypad("bar", bar, &[], &[DOWN, DOWN, UP, RIGHT, LEFT], &[RETURN]);

    // What is typed takes the place of what is there.
    let field = || w::entry("abc").on_change(str::to_owned);
    let x = Do::With(Mods::NUM, u32::from('x'));
    let insert = Do::Key(keysyms::KEY_Insert);
    goes_by_the_keypad("field", field, &[], &[HOME, insert], &[x]);
}

/// What is typed takes the place of what is there after Insert, and no more after another one.
// Mutation checks: do not; do so with a selection; or whatever is held.
#[test]
fn insert_has_a_field_be_typed_over() {
    const INSERT: Do = Do::Key(keysyms::KEY_Insert);
    let x = Do::With(Mods::NUM, u32::from('x'));
    let select = Do::With(Mods::SHIFT, keysyms::KEY_Right);
    let with = |mods| Do::With(mods, keysyms::KEY_Insert);
    let [shift, ctrl, alt, logo] = [Mods::SHIFT, Mods::CTRL, Mods::ALT, Mods::LOGO].map(with);
    let both = with(Mods::CTRL | Mods::SHIFT);
    let cases: [(&[Do], &str); 10] = [
        (&[HOME, x], "xäbc"),
        // With others held it is for something else.
        (&[HOME, shift, x], "xäbc"),
        (&[HOME, ctrl, x], "xäbc"),
        (&[HOME, both, x], "xäbc"),
        (&[HOME, alt, x], "xäbc"),
        (&[HOME, INSERT, logo, x], "xbc"),
        (&[HOME, INSERT, x, x], "xxc"),
        (&[HOME, INSERT, INSERT, x], "xäbc"),
        (&[END, INSERT, x, x], "äbcxx"),
        (&[HOME, INSERT, select, select, x], "xc"),
    ];
    for field in FIELDS {
        for (keys, expected) in cases {
            let view = move || field("äbc");
            let (told, _) = play("", view, &[&[TAB], keys].concat());
            assert_eq!(told.last().map(String::as_str), Some(expected));
        }
    }
}

/// After an undo the caret is where it was, and so is what is typed then.
// Mutation checks: have it be where it was after the edit; or at the end of what was selected.
#[test]
fn an_undo_brings_the_caret_back() {
    const INSERT: Do = Do::Key(keysyms::KEY_Insert);
    const BACKSPACE: Do = Do::Key(keysyms::KEY_BackSpace);
    const DELETE: Do = Do::Key(keysyms::KEY_Delete);
    let [x, y] = ['x', 'y'].map(|letter| Do::With(Mods::NUM, u32::from(letter)));
    let select = Do::With(Mods::SHIFT, keysyms::KEY_Right);
    let undo = Do::With(Mods::CTRL, keysyms::KEY_z);
    let cases: [(&[Do], &str); 6] = [
        (&[HOME, RIGHT, x], "aybc"),
        (&[HOME, RIGHT, select, select, x], "aybc"),
        (&[HOME, RIGHT, select, DELETE], "aybc"),
        (&[END, LEFT, BACKSPACE], "abyc"),
        (&[HOME, DELETE], "yabc"),
        (&[HOME, INSERT, x], "ybc"),
    ];
    // There is no undo of a password.
    let area = |text: &str| w::text_view(text).on_change(str::to_owned);
    for (kind, field) in [FIELDS[0], FIELDS[1], area].into_iter().enumerate() {
        // Nothing is typed over in a text of more lines.
        for (keys, expected) in &cases[..if kind == 2 { 5 } else { 6 }] {
            let all = [&[TAB], *keys, &[undo, y]].concat();
            let (told, _) = play("", move || field("abc"), &all);
            assert_eq!(told.last().map(String::as_str), Some(*expected), "{kind}");
        }
    }
}

/// What is selected can be copied and put in elsewhere; but nobody is told a password.
// Mutation checks: leave out any of the keys; go by them with another one held; copy what is
// hidden.
#[test]
fn a_field_copies_and_pastes() {
    let with = |mods: Mods, key: u32| Do::With(mods, key);
    let select = with(Mods::SHIFT, keysyms::KEY_Right);
    let copies = [keysyms::KEY_c, keysyms::KEY_Insert].map(|key| with(Mods::CTRL, key));
    let pastes = [
        with(Mods::CTRL, keysyms::KEY_v),
        with(Mods::SHIFT, keysyms::KEY_Insert),
    ];
    let others = [
        with(Mods::CTRL | Mods::SHIFT, keysyms::KEY_V),
        with(Mods::CTRL | Mods::ALT, keysyms::KEY_v),
        with(Mods::CTRL | Mods::SHIFT, keysyms::KEY_Insert),
        with(Mods::SHIFT | Mods::LOGO, keysyms::KEY_Insert),
    ];
    for (kind, field) in FIELDS.into_iter().enumerate() {
        let does = |keys: &[Do]| {
            let all = [&[TAB, HOME, select, select], keys].concat();
            play("", move || field("äbc"), &all).0
        };
        for copy in copies {
            for paste in pastes {
                let told = does(&[copy, END, paste]);
                let expected: &[&str] = if kind == 2 { &[] } else { &["äbcäb"] };
                assert_eq!(told, expected, "{kind}");
            }
        }
        let told = does(&[&[copies[0], END], &others[..]].concat());
        assert!(told.is_empty(), "{kind}: {told:?}");
    }
}

/// So it does in a text of more lines, which stay as they are.
// Mutation checks: cut nothing; keep the ends of lines of others; paste it over nothing.
#[test]
fn a_text_view_copies_cuts_and_pastes() {
    let ctrl = |key| Do::With(Mods::CTRL, key);
    let [all, copy, cut, paste] = [
        keysyms::KEY_a,
        keysyms::KEY_c,
        keysyms::KEY_x,
        keysyms::KEY_v,
    ]
    .map(ctrl);
    let insert = Do::With(Mods::SHIFT, keysyms::KEY_Insert);
    let undo = ctrl(keysyms::KEY_z);
    let cases: [(&[Do], &[&str]); 5] = [
        (&[all, copy, END, paste], &["a\nba\nb"]),
        (&[all, cut, insert, paste], &["", "a\nb", "a\nba\nb"]),
        (&[all, copy, paste], &["a\nb"]),
        (&[all, cut, undo], &["", "a\nb"]),
        (&[copy, cut, paste], &[]),
    ];
    for (keys, expected) in cases {
        let view = || w::text_view("a\nb").on_change(str::to_owned);
        let (told, _) = play("", view, &[&[TAB], keys].concat());
        let expected: Vec<String> = expected.iter().map(|it| it.replace('\n', "\\n")).collect();
        assert_eq!(told, expected);
    }
}

/// Where the caret is seen to be a block, after `keys` in a `view` that has the focus then: from
/// one x up to another. It has the height of a line, and what is below it can be read.
fn block(view: impl Fn() -> View<String> + 'static, keys: &[Do]) -> (u32, u32) {
    const INSERT: Do = Do::Key(keysyms::KEY_Insert);
    let sheet = "* { font-size: 20px; } entry, spinbutton, editablelabel { min-height: 40px;
        color: rgb(255, 0, 0); }";
    let all = [keys, &[INSERT, INSERT]].concat();
    let (_, frames) = play(sheet, view, &all);
    let (without, with) = (keys.len(), keys.len() + 1);
    assert_eq!(changed((&frames, without), (&frames, with + 1)), 0);
    let at: Vec<(u32, u32)> = (0..SIZE.1)
        .flat_map(|y| (0..SIZE.0).map(move |x| (x, y)))
        .filter(|&(x, y)| frames.pixel(without, x, y) != frames.pixel(with, x, y))
        .collect();
    assert!(!at.is_empty(), "it is not seen");
    let ends = |of: fn(&(u32, u32)) -> u32| {
        let all = at.iter().map(of);
        (all.clone().min().unwrap_or(0), all.max().unwrap_or(0) + 1)
    };
    let ((left, right), (top, bottom)) = (ends(|at| at.0), ends(|at| at.1));
    assert!(bottom - top > 18, "{top}..{bottom}");
    if keys
        .last()
        .is_some_and(|key| matches!(key, Do::Key(keysyms::KEY_Home)))
    {
        let is_red = |x, y| frames.pixel(with, x, y).is_some_and(|p| p.1 < 100);
        let all = (top..bottom).flat_map(|y| (left..right).map(move |x| (x, y)));
        let light = all.filter(|&(x, y)| !is_red(x, y)).count();
        assert!(light > 5, "{light}");
    }
    (left, right)
}

/// While typing takes the place of what is there, the caret is on that: as wide as it is, and as
/// usual at the end.
// Mutation checks: have it be a line; as wide everywhere; as wide with a selection; let it hang
// out of a full field.
#[test]
fn the_caret_is_a_block_while_typing_over() {
    let select = Do::With(Mods::SHIFT, keysyms::KEY_Right);
    for (kind, field) in FIELDS.into_iter().enumerate() {
        let wide = |keys: &[Do]| {
            let (from, to) = block(
                move || field("Wi").width_request(200),
                &[&[TAB], keys].concat(),
            );
            to - from
        };
        let [wide_one, narrow, end] = [&[HOME][..], &[HOME, RIGHT], &[END]].map(wide);
        if kind == 2 {
            // They are all dots, the one that is not there yet as well.
            assert!(wide_one.abs_diff(narrow) <= 1 && end.abs_diff(narrow) <= 1);
            assert!(narrow > 3, "{narrow}");
        } else {
            assert!(wide_one > 15, "{kind}: {wide_one}");
            assert!((2..9).contains(&narrow), "{kind}: {narrow}");
            assert!((7..15).contains(&end), "{kind}: {end}");
        }
        // The dots go on moving to the left of it, so that where it begins is not to be seen so.
        let long = move || {
            let field = field(&".".repeat(200)).hexpand(true).halign(Align::Fill);
            let beside = w::box_(Orientation::Vertical, []).width_request(100);
            w::box_(Orientation::Horizontal, [field, beside]).halign(Align::Fill)
        };
        let (_, to) = block(long, &[TAB, END]);
        assert!((190..=201).contains(&to), "{kind}: {to}");
        // What is selected is what goes: the caret does not say otherwise.
        let keys = [TAB, HOME, select, Do::Key(keysyms::KEY_Insert)];
        let (_, frames) = play("", move || field("Wi"), &keys);
        assert_eq!(changed((&frames, 3), (&frames, 4)), 0, "{kind}");
    }
    let spin = || w::spin_button(5.0, 0.0, 9.0).on_value_changed(|v| v.to_string());
    let label = || w::editable_label("5").on_change(str::to_owned);
    for keys in [HOME, END] {
        let (from, to) = block(spin, &[TAB, keys]);
        assert!((7..15).contains(&(to - from)), "{from}..{to}");
        let (from, to) = block(label, &[TAB, RETURN, keys]);
        assert!((7..15).contains(&(to - from)), "{from}..{to}");
    }
}

/// It goes with the focus, as any caret does.
// Mutation check: leave it.
#[test]
fn a_block_goes_with_the_focus() {
    const INSERT: Do = Do::Key(keysyms::KEY_Insert);
    let spin = |_: &str| w::spin_button(5.0, 0.0, 9.0).on_value_changed(|v| v.to_string());
    let label = |text: &str| w::editable_label(text).on_change(str::to_owned);
    let [entry, search, password] = FIELDS;
    for (kind, field) in [entry, search, password, spin, label]
        .into_iter()
        .enumerate()
    {
        let view = move || {
            let row = [field("5").width_request(150), w::button("b")];
            w::box_(Orientation::Horizontal, row).halign(Align::Start)
        };
        let starts: &[Do] = if kind == 4 { &[TAB, RETURN] } else { &[TAB] };
        let (_, frames) = play("", view, &[starts, &[INSERT, TAB]].concat());
        let differ = |frame| {
            let all = (0..SIZE.1).flat_map(|y| (0..150).map(move |x| (x, y)));
            all.filter(|&(x, y)| frames.pixel(0, x, y) != frames.pixel(frame, x, y))
                .count()
        };
        let with = starts.len() + 1;
        assert!(differ(with) > 50, "{kind}: {}", differ(with));
        assert_eq!(differ(with + 1), 0, "{kind}");
    }
}

/// So it is when the field gets narrower, or its text another by the application.
// Mutation check: see to it only with a key.
#[test]
fn the_caret_stays_in_a_field_that_changes() {
    const X: Do = Do::With(Mods::SHIFT, keysyms::KEY_x);
    for (kind, field) in FIELDS.into_iter().enumerate() {
        let text = |_| ".".repeat(30);
        let narrower = |told| if told == 0 { 200 } else { 60 };
        let (_, at, _) = carets(field, text, narrower, &[TAB, X]);
        assert!(at[1].is_some_and(|x| x > 70), "{kind}: {at:?}");
        assert!(
            at[2].is_some_and(|x| (50..=60).contains(&x)),
            "{kind}: {at:?}"
        );

        let longer = |told| ".".repeat(if told == 0 { 3 } else { 90 });
        let (_, at, _) = carets(field, longer, |_| 100, &[TAB, X]);
        assert!(at[1].is_some_and(|x| x < 60), "{kind}: {at:?}");
        assert!(
            at[2].is_some_and(|x| (90..=100).contains(&x)),
            "{kind}: {at:?}"
        );
        let shorter = |told| ".".repeat(if told == 0 { 90 } else { 3 });
        let (_, at, _) = carets(field, shorter, |_| 100, &[TAB, X]);
        assert!(at[2].is_some_and(|x| x < 60), "{kind}: {at:?}");
    }
}

/// A key goes by what is typed, and not by what is shown for it.
// Mutation check: ask the layout without a look at what is hidden.
#[test]
fn a_hidden_text_is_edited_by_its_letters() {
    const X: Do = Do::With(Mods::SHIFT, keysyms::KEY_x);
    const BACK: Do = Do::Key(keysyms::KEY_BackSpace);
    const DELETE: Do = Do::Key(keysyms::KEY_Delete);
    let field = || w::password_entry("ab\u{e9}de").on_change(str::to_owned);
    let keys = |all: &[Do]| told(field, all).pop();
    assert_eq!(keys(&[TAB, BACK]).as_deref(), Some("ab\u{e9}d"));
    assert_eq!(keys(&[TAB, LEFT, LEFT, X]).as_deref(), Some("ab\u{e9}xde"));
    assert_eq!(
        keys(&[TAB, HOME, RIGHT, DELETE]).as_deref(),
        Some("a\u{e9}de")
    );
    assert_eq!(keys(&[TAB, LEFT, LEFT, BACK]).as_deref(), Some("abde"));
}

/// A widget that goes with what it does leaves the focus to the nearest that is in view, for the
/// window to have keys still; in a list to the one that took its place.
// Mutation checks, in `FocusPlace::nearest`: find none; the first of all; also what is scrolled
// away, or partly, or insensitive; of two that are as near the earlier; and in `repair_focus`,
// do without.
#[test]
fn the_focus_of_a_widget_that_goes_is_taken_by_the_nearest() {
    let named = |name: &str| w::button(name).key(name).on_click(name.to_string());
    let bar = move || {
        let rows = (0..20).map(|i| named(&format!("row {i}")));
        let rows = w::scrolled_window(w::box_(Orientation::Vertical, rows)).height_request(90);
        let off = w::box_(Orientation::Vertical, [named("off")]).sensitive(false);
        let mut all = vec![named("first"), rows, off];
        if TOLD.get() == 0 {
            all.push(w::box_(Orientation::Horizontal, [named("bar")]));
        }
        w::box_(Orientation::Vertical, all)
    };
    let back = Do::With(Mods::SHIFT, keysyms::KEY_Tab);
    TOLD.set(0);
    let told_all = told(bar, &[back, SPACE, SPACE]);
    assert_eq!(told_all[0], "bar");
    // Each is 20 px high: of the fifth there is but a half within those 90.
    assert_eq!(told_all[1], "row 3", "the last that is all in view");

    let list = move || {
        let is_there = |i: &usize| TOLD.get() == 0 || *i != 1;
        let rows = (0..4).filter(is_there).map(|i| {
            let parts = [named(&format!("name {i}")), named(&format!("remove {i}"))];
            w::box_(Orientation::Horizontal, parts).key(format!("{i}"))
        });
        w::box_(Orientation::Vertical, rows)
    };
    TOLD.set(0);
    let told = told(list, &[TAB, TAB, TAB, TAB, SPACE, SPACE]);
    assert_eq!(told, ["remove 1", "remove 2"]);
}

/// Nobody chose to write in what the focus gets to by itself: it goes past the fields to what is
/// further away, and to one of them only where there is nothing else.
// Mutation checks: do not look for what is safe in `FocusPlace::nearest`; drop a kind of
// `is_changed_by_keys`; leave out the last two wishes.
#[test]
fn the_focus_of_a_widget_that_goes_does_not_land_where_typing_writes() {
    type Field = fn() -> View<String>;
    let fields: [(&str, Field); 5] = [
        ("entry", || w::entry("").on_change(|t| format!("field {t}"))),
        ("text", || {
            w::text_view("").on_change(|t| format!("field {t}"))
        }),
        ("spin", || {
            w::spin_button(5.0, 0.0, 9.0).on_value_changed(|v| format!("field {v}"))
        }),
        ("scale", || {
            w::scale(0.0, 9.0).on_value_changed(|v| format!("field {v}"))
        }),
        ("label", || {
            w::editable_label("x").on_change(|t| format!("field {t}"))
        }),
    ];
    for (kind, field) in fields {
        for has_other in [true, false] {
            let page = move || {
                let named = |name: &str| w::button(name).key(name).on_click(name.to_string());
                let mut all = vec![];
                if has_other {
                    all.push(named("far"));
                }
                all.push(field().key("field"));
                if TOLD.get() == 0 {
                    all.push(named("apply"));
                }
                w::box_(Orientation::Vertical, all)
            };
            TOLD.set(0);
            let back = Do::With(Mods::SHIFT, keysyms::KEY_Tab);
            let next = match has_other {
                true => SPACE,
                false => Do::With(Mods::SHIFT, keysyms::KEY_x),
            };
            let told = told(page, &[back, SPACE, next]);
            assert_eq!(told[0], "apply", "{kind}");
            let second = told.get(1).map(String::as_str);
            if has_other {
                assert_eq!(second, Some("far"), "{kind}");
            } else if kind == "entry" {
                assert_eq!(second, Some("field x"), "it is all there is");
            }
        }
    }
}

/// With less room, as a line of text below takes it, what the user is at stays in view. What they
/// have scrolled away from does not come back.
// Mutation checks: leave the offset; bring it back wherever it was.
#[test]
fn what_is_selected_stays_in_view_with_less_room() {
    let view = |selected: i64| {
        move || {
            let rows = (0..20).map(|_| w::list_box_row(w::label("").height_request(30)));
            let list = w::list_box(rows).prop(PropName::Selected, Prop::Int(selected));
            let page = w::scrolled_window(list).vexpand(true).valign(Align::Fill);
            let page = page.on_scrolled(|to| to as i64);
            let more = TOLD.get() > 0;
            let notice = w::button("").on_click(-1).halign(Align::Fill);
            let notice = notice.height_request(if more { 120 } else { 40 });
            w::box_(Orientation::Vertical, [page, notice])
                .vexpand(true)
                .valign(Align::Fill)
                .halign(Align::Fill)
                .hexpand(true)
        }
    };
    let sheet = "* { padding: 0; margin: 0; border: none; min-height: 0; }";
    let click = Do::Click(150.0, 250.0);
    // Of 220 px 140 are left.
    let of = |selected| {
        TOLD.set(0);
        play(sheet, view(selected), &[click]).0
    };
    assert_eq!(of(2), ["-1"]);
    assert_eq!(of(6), ["-1", "74"]);
    assert_eq!(of(12), ["-1"]);
}

/// Tab goes from left to right in a row, also if one of it is higher than the others or sits a
/// little lower, and then to the next row.
// Mutation check: have only those in a row whose middles are level to half a px.
#[test]
fn tab_goes_along_a_row_of_uneven_buttons() {
    let view = || {
        let one = |at: usize, height: i32| {
            let button = w::button("").on_click(at).width_request(40);
            button.height_request(height).valign(Align::Start)
        };
        let row = |all| w::box_(Orientation::Horizontal, all);
        let rows = [
            row([one(0, 40), one(1, 34), one(2, 40), one(3, 46)]),
            row([one(4, 46), one(5, 34), one(6, 40), one(7, 40)]),
        ];
        w::box_(Orientation::Vertical, rows)
    };
    let keys: Vec<Do> = (0..8).flat_map(|_| [TAB, SPACE]).collect();
    assert_eq!(told(view, &keys), ["0", "1", "2", "3", "4", "5", "6", "7"]);
}

/// What a field does with a key is its own, and the box around it hears only of the others. The
/// nearest box that has a use for one is the only one that gets it.
// Mutation checks: ask the box first; go on after one has had a use for it.
#[test]
fn a_box_hears_of_keys_that_a_field_has_no_use_for() {
    use icedtea_ui::window::keyboard::KeyEvent;
    let is = |sym, msg: &'static str| {
        move |key: &KeyEvent| (key.keysym.raw() == sym).then(|| msg.to_owned())
    };
    let view = move || {
        let field = w::entry("ab").on_change(|text| format!("has {text}"));
        let inner = w::box_(Orientation::Vertical, [field]);
        let inner = inner.on_key_declined(is(keysyms::KEY_Menu, "inner menu"));
        let button = w::button("b");
        w::box_(Orientation::Vertical, [inner, button])
            .on_key(is(keysyms::KEY_F5, "first"))
            .on_key_declined(move |key| match key.keysym.raw() {
                keysyms::KEY_BackSpace => Some("back".to_owned()),
                keysyms::KEY_Menu => Some("menu".to_owned()),
                keysyms::KEY_F5 => Some("declined".to_owned()),
                _ => None,
            })
    };
    let [back, menu, f5] =
        [keysyms::KEY_BackSpace, keysyms::KEY_Menu, keysyms::KEY_F5].map(Do::Key);
    let all = [TAB, END, back, back, back, menu, f5, TAB, back, menu, f5];
    let told = told(view, &all);
    assert_eq!(
        told,
        [
            "has a",
            "has ",
            "back",
            "inner menu",
            "first",
            "back",
            "menu",
            "first"
        ]
    );
}
