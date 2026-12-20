//! Space and Return press the focused button, unless something has its own use
//! for the key.

use std::cell::RefCell;
use std::rc::Rc;

use icedtea_ui::anim::ManualClock;
use icedtea_ui::css::cascade::CompiledSheet;
use icedtea_ui::icons::IconTheme;
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::app::ScriptStep;
use icedtea_ui::view::builders::{box_, button};
use icedtea_ui::view::{App, Cmd};
use icedtea_ui::widgets::Orientation;
use icedtea_ui::window::keyboard::{KeyEvent, Mods};
use icedtea_ui::window::{InputEvent, SurfaceTarget};
use xkbcommon::xkb::{Keysym, keysyms};

fn key<Msg>(sym: u32, pressed: bool, repeat: bool, mods: Mods) -> ScriptStep<Msg> {
    ScriptStep::Event(InputEvent::Key(KeyEvent {
        keycode: 0,
        keysym: Keysym::from(sym),
        base: Keysym::from(sym),
        utf8: None,
        mods,
        consumed: Mods::empty(),
        pressed,
        repeat,
        serial: 0,
        time_ms: 0,
    }))
}

/// Focus the one button, send `keys`, and return the messages. With `capture`
/// the container takes every key first, as the shortcut recorder does.
fn run(capture: bool, keys: Vec<ScriptStep<&'static str>>) -> Vec<&'static str> {
    let log: Rc<RefCell<Vec<&'static str>>> = Rc::default();
    let sink = Rc::clone(&log);
    let mut steps = vec![
        ScriptStep::Capture,
        ScriptStep::Event(InputEvent::KeyboardEnter {
            serial: 1,
            target: SurfaceTarget::Window,
        }),
    ];
    steps.extend(keys);
    App::new(
        (),
        move |(): &mut (), msg| {
            sink.borrow_mut().push(msg);
            Cmd::None
        },
        move |()| {
            box_(Orientation::Vertical, [button("go").on_click("pressed")])
                .on_key(move |_| capture.then_some("captured"))
        },
    )
    .with_autofocus_first(true)
    .with_sheet(CompiledSheet::compile("button { min-height: 30px; }"))
    .with_fonts(FontDatabase::probe_only())
    .with_icons(IconTheme::with_name_and_roots("hicolor", Vec::new()))
    .run_offscreen((100, 60), Rc::new(ManualClock::new()), steps)
    .expect("the offscreen loop runs");
    log.take()
}

#[test]
fn space_and_return_press_the_focused_button_once() {
    for sym in [keysyms::KEY_space, keysyms::KEY_Return] {
        let held = vec![
            key(sym, true, false, Mods::empty()),
            key(sym, true, true, Mods::empty()),
            key(sym, false, false, Mods::empty()),
        ];
        assert_eq!(run(false, held), ["pressed"]);
    }
}

#[test]
fn other_keys_and_shortcuts_do_not() {
    let keys = vec![
        key(keysyms::KEY_a, true, false, Mods::empty()),
        key(keysyms::KEY_Return, true, false, Mods::CTRL),
        key(keysyms::KEY_Return, true, false, Mods::LOGO),
    ];
    assert!(run(false, keys).is_empty());
}

#[test]
fn a_key_handler_around_the_button_comes_first() {
    let keys = vec![key(keysyms::KEY_Return, true, false, Mods::empty())];
    assert_eq!(run(true, keys), ["captured"]);
}

/// Apply greys itself out when it has saved, and keeps the focus.
#[test]
fn a_button_that_became_insensitive_is_not_pressed() {
    let presses = Rc::new(std::cell::Cell::new(0));
    let count = Rc::clone(&presses);
    let press = || key(keysyms::KEY_Return, true, false, Mods::empty());
    App::new(
        true,
        move |sensitive: &mut bool, ()| {
            count.set(count.get() + 1);
            *sensitive = false;
            Cmd::None
        },
        |sensitive| button("apply").sensitive(*sensitive).on_click(()),
    )
    .with_autofocus_first(true)
    .with_sheet(CompiledSheet::compile("button { min-height: 30px; }"))
    .with_fonts(FontDatabase::probe_only())
    .with_icons(IconTheme::with_name_and_roots("hicolor", Vec::new()))
    .run_offscreen(
        (100, 60),
        Rc::new(ManualClock::new()),
        vec![
            ScriptStep::Capture,
            ScriptStep::Event(InputEvent::KeyboardEnter {
                serial: 1,
                target: SurfaceTarget::Window,
            }),
            press(),
            ScriptStep::Capture,
            press(),
        ],
    )
    .expect("the offscreen loop runs");
    assert_eq!(presses.get(), 1);
}
