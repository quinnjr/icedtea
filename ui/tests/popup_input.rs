//! P5's toolkit enablement: popup keys reach the model, input reaches popup
//! surfaces, and an open popup tracks the model (contract §6 P5-D1/D2/D4).
//!
//! Offscreen throughout: `run_offscreen` builds `Cmd::OpenPopup`'s payload
//! into a real retained tree and composites it, so every property here is
//! observable with no compositor.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use icedtea_ui::anim::ManualClock;
use icedtea_ui::css::cascade::CompiledSheet;
use icedtea_ui::layout::Rect;
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::builders::{box_, button};
use icedtea_ui::view::{App, Cmd, PopupEvent, ScriptStep, View};
use icedtea_ui::widgets::Orientation;
use icedtea_ui::window::popup::{PopupAnchorPoint, PopupKey, Positioner};
use icedtea_ui::window::{BTN_LEFT, InputEvent, SurfaceTarget};

#[derive(Clone, Debug, PartialEq)]
enum Msg {
    Open,
    Opened(PopupKey),
    Dismissed(PopupKey),
    Picked(u32),
}

/// The model every test in this file drives.
#[derive(Default)]
struct Model {
    open: Option<PopupKey>,
}

fn sheet() -> CompiledSheet {
    CompiledSheet::compile(
        "window { background-color: #ffffff; } \
         box { background-color: #ffffff; } \
         button { min-width: 40px; min-height: 20px; background-color: #808080; }",
    )
}

#[test]
fn an_app_learns_the_key_of_the_popup_it_opened_and_of_its_dismissal() {
    let log: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let sink = log.clone();
    let clock = Rc::new(ManualClock::new());

    let app = App::new(
        Model::default(),
        move |m: &mut Model, msg: Msg| match msg {
            Msg::Open => Cmd::OpenPopup {
                anchor: PopupAnchorPoint::Rect(Rect::new(0.0, 0.0, 40.0, 20.0)),
                positioner: Positioner::menu(Rect::new(0.0, 0.0, 40.0, 20.0), (80, 40)),
                view: Rc::new(|| box_(Orientation::Vertical, [button::<Msg>("row")])),
            },
            Msg::Opened(key) => {
                m.open = Some(key);
                sink.borrow_mut().push(format!("opened {}", key.raw()));
                Cmd::None
            }
            Msg::Dismissed(key) => {
                if m.open == Some(key) {
                    m.open = None;
                }
                sink.borrow_mut().push(format!("dismissed {}", key.raw()));
                Cmd::None
            }
            Msg::Picked(_) => Cmd::None,
        },
        |_m: &Model| box_(Orientation::Horizontal, [button::<Msg>("clip")]),
    )
    .with_sheet(sheet())
    .with_fonts(FontDatabase::probe_only())
    .on_popup(|ev| match ev {
        PopupEvent::Opened(key) => Some(Msg::Opened(key)),
        PopupEvent::Dismissed(key) => Some(Msg::Dismissed(key)),
        #[allow(unreachable_patterns, reason = "PopupEvent is #[non_exhaustive]")]
        _ => None,
    });

    app.run_offscreen(
        (200, 60),
        clock,
        vec![
            ScriptStep::Message(Msg::Open),
            ScriptStep::Advance(Duration::from_millis(16)),
            ScriptStep::Event(InputEvent::PopupDone(PopupKey::from_raw(0))),
            ScriptStep::Advance(Duration::from_millis(16)),
        ],
    )
    .expect("offscreen run");

    assert_eq!(
        log.borrow().as_slice(),
        ["opened 0".to_string(), "dismissed 0".to_string()],
        "on_popup must report both halves of a popup's life, in order"
    );
}

/// An Escape that ends a drag in a popup leaves the popup, and the next one closes it.
// Mutation checks: leave `ends_drag` out of `dismiss_popup_on_escape`, or `is_spent`.
#[test]
fn an_escape_ends_a_drag_in_a_popup_before_it_closes_that() {
    let log: Rc<RefCell<Vec<String>>> = Rc::default();
    let sink = Rc::clone(&log);
    let app = App::new(
        Model::default(),
        move |_: &mut Model, msg: Msg| match msg {
            Msg::Open => Cmd::OpenPopup {
                anchor: PopupAnchorPoint::Rect(Rect::new(0.0, 0.0, 40.0, 20.0)),
                positioner: Positioner::menu(Rect::new(0.0, 0.0, 40.0, 20.0), (80, 40)),
                view: Rc::new(|| {
                    let row = button::<Msg>("row")
                        .drag_source("row")
                        .on_drag_start(Msg::Picked(1))
                        .on_drag_end(|_| Msg::Picked(2));
                    box_(Orientation::Vertical, [row])
                }),
            },
            other => {
                sink.borrow_mut().push(format!("{other:?}"));
                Cmd::None
            }
        },
        |_: &Model| box_(Orientation::Horizontal, [button::<Msg>("clip")]),
    )
    .with_sheet(sheet())
    .with_fonts(FontDatabase::probe_only())
    .on_popup(|ev| match ev {
        PopupEvent::Dismissed(key) => Some(Msg::Dismissed(key)),
        _ => None,
    });
    let target = SurfaceTarget::Popup(PopupKey::from_raw(0));
    let escape = |pressed: bool, repeat: bool| {
        let mut key = icedtea_ui::widgets::headless::Headless::key("Escape");
        (key.pressed, key.repeat) = (pressed, repeat);
        ScriptStep::Event(InputEvent::Key(key))
    };
    app.run_offscreen(
        (200, 60),
        Rc::new(ManualClock::new()),
        vec![
            ScriptStep::Message(Msg::Open),
            ScriptStep::Advance(Duration::from_millis(16)),
            ScriptStep::Event(InputEvent::KeyboardEnter { serial: 1, target }),
            ScriptStep::Event(InputEvent::PointerEnter {
                x: 30.0,
                y: 10.0,
                serial: 1,
                target,
            }),
            ScriptStep::Event(InputEvent::PointerButton {
                button: BTN_LEFT,
                pressed: true,
                serial: 2,
                time_ms: 0,
            }),
            ScriptStep::Event(InputEvent::PointerMotion {
                x: 50.0,
                y: 10.0,
                time_ms: 0,
            }),
            escape(true, false),
            escape(true, true),
            escape(false, false),
            ScriptStep::Message(Msg::Picked(3)),
            escape(true, false),
        ],
    )
    .expect("offscreen run");
    let closed = format!("{:?}", Msg::Dismissed(PopupKey::from_raw(0)));
    assert_eq!(
        log.borrow().as_slice(),
        ["Picked(1)", "Picked(2)", "Picked(3)", closed.as_str()]
    );
}

#[test]
fn a_click_inside_a_popup_reaches_the_popups_own_handler() {
    let clock = Rc::new(ManualClock::new());
    let picked: Rc<RefCell<Vec<u32>>> = Rc::new(RefCell::new(Vec::new()));
    let sink = picked.clone();

    let app = App::new(
        Model::default(),
        move |m: &mut Model, msg: Msg| match msg {
            Msg::Open => Cmd::OpenPopup {
                anchor: PopupAnchorPoint::Rect(Rect::new(0.0, 0.0, 40.0, 20.0)),
                positioner: Positioner::menu(Rect::new(0.0, 0.0, 40.0, 20.0), (80, 40)),
                view: Rc::new(|| {
                    box_(
                        Orientation::Vertical,
                        [button::<Msg>("row").on_click(Msg::Picked(7))],
                    )
                }),
            },
            Msg::Opened(key) => {
                m.open = Some(key);
                Cmd::None
            }
            Msg::Dismissed(_) => {
                m.open = None;
                Cmd::None
            }
            Msg::Picked(id) => {
                sink.borrow_mut().push(id);
                Cmd::None
            }
        },
        |_m: &Model| box_(Orientation::Horizontal, [button::<Msg>("clip")]),
    )
    .with_sheet(sheet())
    .with_fonts(FontDatabase::probe_only())
    .on_popup(|ev| match ev {
        PopupEvent::Opened(key) => Some(Msg::Opened(key)),
        PopupEvent::Dismissed(key) => Some(Msg::Dismissed(key)),
        #[allow(unreachable_patterns, reason = "PopupEvent is #[non_exhaustive]")]
        _ => None,
    });

    let popup = SurfaceTarget::Popup(PopupKey::from_raw(0));
    app.run_offscreen(
        (200, 60),
        clock,
        vec![
            ScriptStep::Message(Msg::Open),
            ScriptStep::Advance(Duration::from_millis(16)),
            // Enter the *popup* surface: its coordinates are its own, so the
            // row's centre is a few pixels in, not wherever the window's tree
            // happens to have a button.
            ScriptStep::Event(InputEvent::PointerEnter {
                x: 20.0,
                y: 10.0,
                serial: 1,
                target: popup,
            }),
            ScriptStep::Event(InputEvent::PointerButton {
                button: BTN_LEFT,
                pressed: true,
                serial: 2,
                time_ms: 0,
            }),
            ScriptStep::Event(InputEvent::PointerButton {
                button: BTN_LEFT,
                pressed: false,
                serial: 3,
                time_ms: 1,
            }),
            ScriptStep::Advance(Duration::from_millis(16)),
        ],
    )
    .expect("offscreen run");

    assert_eq!(
        picked.borrow().as_slice(),
        [7],
        "a click on a popup surface must be hit-tested against that popup's tree"
    );
}

#[test]
fn a_click_on_the_window_still_reaches_the_window_after_a_popup_opened() {
    let clock = Rc::new(ManualClock::new());
    let picked: Rc<RefCell<Vec<u32>>> = Rc::new(RefCell::new(Vec::new()));
    let sink = picked.clone();

    let app = App::new(
        Model::default(),
        move |m: &mut Model, msg: Msg| match msg {
            Msg::Open => Cmd::OpenPopup {
                anchor: PopupAnchorPoint::Rect(Rect::new(0.0, 0.0, 40.0, 20.0)),
                positioner: Positioner::menu(Rect::new(0.0, 0.0, 40.0, 20.0), (80, 40)),
                view: Rc::new(|| {
                    box_(
                        Orientation::Vertical,
                        [button::<Msg>("row").on_click(Msg::Picked(7))],
                    )
                }),
            },
            Msg::Opened(key) => {
                m.open = Some(key);
                Cmd::None
            }
            Msg::Dismissed(_) => {
                m.open = None;
                Cmd::None
            }
            Msg::Picked(id) => {
                sink.borrow_mut().push(id);
                Cmd::None
            }
        },
        |_m: &Model| {
            box_(
                Orientation::Horizontal,
                [button::<Msg>("clip").on_click(Msg::Picked(1))],
            )
        },
    )
    .with_sheet(sheet())
    .with_fonts(FontDatabase::probe_only())
    .on_popup(|ev| match ev {
        PopupEvent::Opened(key) => Some(Msg::Opened(key)),
        PopupEvent::Dismissed(key) => Some(Msg::Dismissed(key)),
        #[allow(unreachable_patterns, reason = "PopupEvent is #[non_exhaustive]")]
        _ => None,
    });

    let popup = SurfaceTarget::Popup(PopupKey::from_raw(0));
    app.run_offscreen(
        (200, 60),
        clock,
        vec![
            ScriptStep::Message(Msg::Open),
            ScriptStep::Advance(Duration::from_millis(16)),
            ScriptStep::Event(InputEvent::PointerEnter {
                x: 20.0,
                y: 10.0,
                serial: 1,
                target: popup,
            }),
            ScriptStep::Event(InputEvent::PointerLeave),
            // Back on the window: the enter carries `SurfaceTarget::Window`,
            // which is what puts routing back on the window's tree. The
            // window's box centres its lone child (`layout::container_style`,
            // "GTK's box centres a child that asked for nothing"), so the
            // "clip" button sits at (80, 20)-(120, 40) in this 200x60 canvas
            // -- its centre, not the popup row's local (20, 10), is what a
            // click on the window itself must land on.
            ScriptStep::Event(InputEvent::pointer_enter(100.0, 30.0, 4)),
            ScriptStep::Event(InputEvent::PointerButton {
                button: BTN_LEFT,
                pressed: true,
                serial: 5,
                time_ms: 2,
            }),
            ScriptStep::Event(InputEvent::PointerButton {
                button: BTN_LEFT,
                pressed: false,
                serial: 6,
                time_ms: 3,
            }),
            ScriptStep::Advance(Duration::from_millis(16)),
        ],
    )
    .expect("offscreen run");

    assert_eq!(
        picked.borrow().as_slice(),
        [1],
        "leaving a popup must put routing back on the window's own tree"
    );
}

/// A press on what a popup's next view disables is over, as in the window: it
/// does not count again once that is enabled again.
///
/// Mutation check: leave the popup's tree out of `cancel_disabled_press`.
#[test]
fn a_press_in_a_popup_ends_as_its_button_is_disabled() {
    let run = |toggles: usize| {
        let picked: Rc<RefCell<Vec<u32>>> = Rc::default();
        let sink = picked.clone();
        let on = Rc::new(std::cell::Cell::new(true));
        let app = App::new(
            (),
            move |(): &mut (), msg: Msg| match msg {
                Msg::Open => {
                    let on = on.clone();
                    Cmd::OpenPopup {
                        anchor: PopupAnchorPoint::Rect(Rect::new(0.0, 0.0, 40.0, 20.0)),
                        positioner: Positioner::menu(Rect::new(0.0, 0.0, 40.0, 20.0), (80, 40)),
                        view: Rc::new(move || {
                            let row = button::<Msg>("row").on_click(Msg::Picked(7));
                            box_(Orientation::Vertical, [row.sensitive(on.get())])
                        }),
                    }
                }
                Msg::Picked(0) => {
                    on.set(!on.get());
                    Cmd::None
                }
                Msg::Picked(id) => {
                    sink.borrow_mut().push(id);
                    Cmd::None
                }
                Msg::Opened(_) | Msg::Dismissed(_) => Cmd::None,
            },
            |(): &()| box_(Orientation::Horizontal, []),
        )
        .with_sheet(sheet())
        .with_fonts(FontDatabase::probe_only());
        let button = |pressed| {
            ScriptStep::Event(InputEvent::PointerButton {
                button: BTN_LEFT,
                pressed,
                serial: 2,
                time_ms: 0,
            })
        };
        let mut script = vec![
            ScriptStep::Message(Msg::Open),
            ScriptStep::Advance(Duration::from_millis(16)),
            ScriptStep::Event(InputEvent::PointerEnter {
                x: 40.0,
                y: 10.0,
                serial: 1,
                target: SurfaceTarget::Popup(PopupKey::from_raw(0)),
            }),
            button(true),
        ];
        script.extend((0..toggles).map(|_| ScriptStep::Message(Msg::Picked(0))));
        script.push(button(false));
        app.run_offscreen((200, 60), Rc::new(ManualClock::new()), script)
            .expect("offscreen run");
        picked.take()
    };
    assert_eq!(run(0), [7]);
    assert!(run(2).is_empty());
}

#[test]
fn an_open_popup_is_rebuilt_from_the_model_every_fold() {
    let clock = Rc::new(ManualClock::new());
    let rows: Rc<RefCell<Vec<u32>>> = Rc::new(RefCell::new(vec![1, 2]));
    let payload_rows = rows.clone();
    // The swap has to happen *through* a folded message, not as a plain
    // Rust statement between two script steps: `run_offscreen` takes an
    // already-built `Vec<ScriptStep>`, so anything run while assembling it
    // executes before the app has processed a single step, popup included.
    // `Msg::Picked(0)` (id 0 is never a real row) is the vehicle: its fold
    // is scripted to land between the two clicks below.
    let swap_rows = rows.clone();
    let picked: Rc<RefCell<Vec<u32>>> = Rc::new(RefCell::new(Vec::new()));
    let sink = picked.clone();

    let app = App::new(
        Model::default(),
        move |m: &mut Model, msg: Msg| match msg {
            Msg::Open => {
                let source = payload_rows.clone();
                Cmd::OpenPopup {
                    anchor: PopupAnchorPoint::Rect(Rect::new(0.0, 0.0, 40.0, 20.0)),
                    positioner: Positioner::menu(Rect::new(0.0, 0.0, 40.0, 20.0), (80, 60)),
                    view: Rc::new(move || {
                        let children: Vec<View<Msg>> = source
                            .borrow()
                            .iter()
                            .map(|id| {
                                let id = *id;
                                button::<Msg>("row").on_click(Msg::Picked(id))
                            })
                            .collect();
                        box_(Orientation::Vertical, children)
                    }),
                }
            }
            Msg::Opened(key) => {
                m.open = Some(key);
                Cmd::None
            }
            Msg::Dismissed(_) => {
                m.open = None;
                Cmd::None
            }
            Msg::Picked(0) => {
                // Replace the popup's source data behind its back, mid-fold:
                // the fold this produces is what `rebuild_popups` must pick
                // up before the next click.
                *swap_rows.borrow_mut() = vec![9];
                sink.borrow_mut().push(0);
                Cmd::None
            }
            Msg::Picked(id) => {
                sink.borrow_mut().push(id);
                Cmd::None
            }
        },
        |_m: &Model| box_(Orientation::Horizontal, [button::<Msg>("clip")]),
    )
    .with_sheet(sheet())
    .with_fonts(FontDatabase::probe_only())
    .on_popup(|ev| match ev {
        PopupEvent::Opened(key) => Some(Msg::Opened(key)),
        PopupEvent::Dismissed(key) => Some(Msg::Dismissed(key)),
        #[allow(unreachable_patterns, reason = "PopupEvent is #[non_exhaustive]")]
        _ => None,
    });

    let popup = SurfaceTarget::Popup(PopupKey::from_raw(0));
    // The popup's box hugs its content and is centred in the 80x60
    // positioner (contract §3's `Container::Box` always centres, GTK-style),
    // so row 0's centre moves as the row count changes: (40, 20) with two
    // 20px rows, (40, 30) with one. Clicking each state's own centre for row
    // 0 -- not a fixed pixel -- is what proves the popup re-laid-out from
    // the *current* model rather than the one it opened with.
    let click = |serial: u32, y: f64| {
        vec![
            ScriptStep::Event(InputEvent::PointerEnter {
                x: 40.0,
                y,
                serial,
                target: popup,
            }),
            ScriptStep::Event(InputEvent::PointerButton {
                button: BTN_LEFT,
                pressed: true,
                serial: serial + 1,
                time_ms: serial,
            }),
            ScriptStep::Event(InputEvent::PointerButton {
                button: BTN_LEFT,
                pressed: false,
                serial: serial + 2,
                time_ms: serial + 1,
            }),
            ScriptStep::Event(InputEvent::PointerLeave),
            ScriptStep::Advance(Duration::from_millis(16)),
        ]
    };

    let mut script = vec![
        ScriptStep::Message(Msg::Open),
        ScriptStep::Advance(Duration::from_millis(16)),
    ];
    script.extend(click(1, 20.0));
    script.push(ScriptStep::Message(Msg::Picked(0)));
    script.push(ScriptStep::Advance(Duration::from_millis(16)));
    script.extend(click(11, 30.0));

    app.run_offscreen((200, 80), clock, script)
        .expect("offscreen run");

    assert_eq!(
        picked.borrow().as_slice(),
        [1, 0, 9],
        "the second click must reach the rebuilt row 9, not the stale row 1"
    );
}

/// A button pressed by key looks pressed for a moment, in a popup too.
#[test]
fn a_popup_button_stops_looking_pressed_after_a_key_press() {
    use icedtea_ui::window::keyboard::{KeyEvent, Mods};
    use xkbcommon::xkb::{Keysym, keysyms};
    let key = |sym: u32| {
        ScriptStep::Event(InputEvent::Key(KeyEvent {
            keycode: 0,
            keysym: Keysym::from(sym),
            base: Keysym::from(sym),
            utf8: None,
            mods: Mods::empty(),
            consumed: Mods::empty(),
            pressed: true,
            repeat: false,
            serial: 0,
            time_ms: 0,
        }))
    };
    let app = App::new(
        (),
        |(): &mut (), msg: Msg| match msg {
            Msg::Open => Cmd::OpenPopup {
                anchor: PopupAnchorPoint::Rect(Rect::new(0.0, 0.0, 40.0, 20.0)),
                positioner: Positioner::menu(Rect::new(0.0, 0.0, 40.0, 20.0), (80, 40)),
                view: Rc::new(|| {
                    box_(
                        Orientation::Vertical,
                        [button::<Msg>("row").on_click(Msg::Picked(7))],
                    )
                }),
            },
            _ => Cmd::None,
        },
        |()| box_(Orientation::Horizontal, [button::<Msg>("clip")]),
    )
    .with_sheet(CompiledSheet::compile(
        "button { min-width: 40px; min-height: 20px; background-color: #808080; } \
         button.keyboard-activating { background-color: #ff0000; }",
    ))
    .with_fonts(FontDatabase::probe_only());
    let frames = app
        .run_offscreen(
            (200, 60),
            Rc::new(ManualClock::new()),
            vec![
                ScriptStep::Message(Msg::Open),
                ScriptStep::Advance(Duration::from_millis(16)),
                ScriptStep::Event(InputEvent::KeyboardEnter {
                    serial: 1,
                    target: SurfaceTarget::Popup(PopupKey::from_raw(0)),
                }),
                key(keysyms::KEY_Tab),
                ScriptStep::Capture,
                key(keysyms::KEY_space),
                ScriptStep::Capture,
                ScriptStep::Advance(Duration::from_secs(1)),
                ScriptStep::Capture,
            ],
        )
        .expect("offscreen run");
    let popup = |frame| {
        (20..60)
            .flat_map(|y| (0..80).map(move |x| (x, y)))
            .map(|(x, y)| frames.pixel(frame, x, y))
            .collect::<Vec<_>>()
    };
    assert!(popup(0) != popup(1), "the key press shows");
    assert!(popup(0) == popup(2), "and wears off");
}

/// A spin button is not told that the focus is in a popup. It may be scrolled over
/// meanwhile. What comes after is no part of the notch from before.
// Mutation check: forget that part at `FocusOut` only, or when it is scrolled over only.
#[test]
fn a_notch_begun_before_a_popup_took_the_focus_is_over() {
    for meanwhile in [Some(1.0), None] {
        turn_around_a_popup(meanwhile);
    }
}

fn turn_around_a_popup(meanwhile: Option<f32>) {
    use icedtea_ui::layout::Align::Fill;
    use icedtea_ui::window::keyboard::{KeyEvent, Mods};
    use icedtea_ui::window::pointer::{Scroll, ScrollSource};
    use xkbcommon::xkb::keysyms;
    let wheel = |dy| {
        ScriptStep::Event(InputEvent::Scroll(Scroll {
            dx: 0.0,
            dy,
            source: ScrollSource::Wheel,
            stop: false,
            time_ms: 0,
        }))
    };
    let press = |pressed| {
        ScriptStep::Event(InputEvent::PointerButton {
            button: BTN_LEFT,
            pressed,
            serial: 1,
            time_ms: 0,
        })
    };
    let keyboard = |target| ScriptStep::Event(InputEvent::KeyboardEnter { serial: 1, target });
    let popup = PopupKey::from_raw(0);
    let values = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&values);
    let app = App::new(
        (),
        move |(): &mut (), msg: Msg| match msg {
            Msg::Open => Cmd::OpenPopup {
                anchor: PopupAnchorPoint::Rect(Rect::new(0.0, 0.0, 40.0, 20.0)),
                positioner: Positioner::menu(Rect::new(0.0, 0.0, 40.0, 20.0), (80, 40)),
                view: Rc::new(|| box_(Orientation::Vertical, [button::<Msg>("row")])),
            },
            Msg::Picked(value) => {
                sink.borrow_mut().push(value);
                Cmd::None
            }
            _ => Cmd::None,
        },
        |()| {
            let spin = icedtea_ui::widgets::spin_button::spin_button(50.0, 0.0, 100.0)
                .halign(Fill)
                .height_request(60)
                .on_value_changed(|value| Msg::Picked(value as u32));
            box_(Orientation::Vertical, [spin]).halign(Fill)
        },
    )
    .with_sheet(sheet())
    .with_fonts(FontDatabase::probe_only());
    app.run_offscreen(
        (200, 60),
        Rc::new(ManualClock::new()),
        vec![
            ScriptStep::Advance(Duration::from_millis(16)),
            keyboard(SurfaceTarget::Window),
            ScriptStep::Event(InputEvent::pointer_enter(20.0, 30.0, 1)),
            press(true),
            press(false),
            wheel(30.0),
            ScriptStep::Message(Msg::Open),
            ScriptStep::Advance(Duration::from_millis(16)),
            keyboard(SurfaceTarget::Popup(popup)),
            ScriptStep::Event(InputEvent::Key(KeyEvent {
                keycode: 0,
                keysym: keysyms::KEY_Tab.into(),
                base: keysyms::KEY_Tab.into(),
                utf8: None,
                mods: Mods::empty(),
                consumed: Mods::empty(),
                pressed: true,
                repeat: false,
                serial: 0,
                time_ms: 0,
            })),
            meanwhile.map_or(ScriptStep::Advance(Duration::from_millis(16)), wheel),
            ScriptStep::Event(InputEvent::PopupDone(popup)),
            keyboard(SurfaceTarget::Window),
            ScriptStep::Advance(Duration::from_millis(16)),
            wheel(40.0),
            ScriptStep::Message(Msg::Picked(0)),
            wheel(20.0),
            ScriptStep::Advance(Duration::from_millis(16)),
        ],
    )
    .expect("offscreen run");
    assert_eq!(*values.borrow(), [0, 49], "{meanwhile:?}");
}
