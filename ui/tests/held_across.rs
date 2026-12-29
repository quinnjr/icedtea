//! A press that is held while the pointer goes from the window to its popup, or back: a drag that
//! is dropped on the other one, or nowhere, and what is hovered after it.

use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_harness::{Compositor, TestClient, VirtualKeyboardClient, VirtualPointerClient};
use icedtea_ui::anim::ManualClock;
use icedtea_ui::css::cascade::CompiledSheet;
use icedtea_ui::icons::IconTheme;
use icedtea_ui::layout::Rect;
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::builders::{box_, button};
use icedtea_ui::view::{App, Cmd, PopupEvent, ScriptStep, View};
use icedtea_ui::widgets::headless::Headless;
use icedtea_ui::widgets::types::Orientation;
use icedtea_ui::window::layer::BTN_LEFT;
use icedtea_ui::window::popup::{PopupAnchorPoint, PopupKey, Positioner};
use icedtea_ui::window::{InputEvent, Role, SurfaceSpec, SurfaceTarget, Window};

const BTN_RIGHT: u32 = 0x111;
const KEY_ESC: u32 = 1;
const TITLE_BAR_HEIGHT: i32 = 28;

/// The window has three buttons over each other at its top, each of 30 pixels, and the popup, which
/// is [`GAP`] below them, two.
const WINDOW: (u32, u32) = (240, 90);
const POPUP: (u32, u32) = (240, 60);
const GAP: u32 = 20;

/// Points on the window, from its own corner.
const FIRST: (f64, f64) = (50.0, 15.0);
const SECOND: (f64, f64) = (50.0, 45.0);
const IN_THE_GAP: (f64, f64) = (50.0, 100.0);
const IN_POPUP: (f64, f64) = (50.0, 125.0);
const LOWER_IN_POPUP: (f64, f64) = (50.0, 155.0);

#[derive(Clone, Debug)]
enum Msg {
    Open,
    Popup(PopupEvent),
    Close,
    Did(String),
}

#[derive(Default)]
struct Model {
    log: Arc<Mutex<Vec<String>>>,
    popup: Option<PopupKey>,
    is_real: bool,
    /// The parts of the window take a drop only once a drag of one of them is known.
    is_late: bool,
}

/// A button that can be dragged and dropped on, and tells all of it.
fn part(name: &'static str, takes_drops: bool) -> View<Msg> {
    let did = move |what: &str| Msg::Did(format!("{name} {what}"));
    let part = button(name).id(name).drag_source(name);
    let part = if takes_drops {
        part.drop_accept("text/plain")
    } else {
        part
    };
    part.on_drag_start(did("dragged"))
        .on_drag_enter(did("entered"))
        .on_drag_leave(did("left"))
        .on_drag_end(move |is_dropped| did(&format!("ended {is_dropped}")))
        .on_drop(move |what| did(&format!("got {what}")))
        .on_hover(move |is_on| did(if is_on { "hovered" } else { "unhovered" }))
        .on_click(did("clicked"))
}

fn parts(names: &[&'static str], takes_drops: bool) -> View<Msg> {
    let rest = box_(Orientation::Vertical, Vec::new()).vexpand(true);
    let parts = names
        .iter()
        .map(|name| part(name, takes_drops))
        .chain([rest]);
    box_(Orientation::Vertical, parts)
}

fn app(model: Model) -> App<Model, Msg> {
    let update = |model: &mut Model, msg: Msg| {
        match msg {
            Msg::Open => {
                // Offscreen nobody places it, and it is where its anchor ends.
                let (height, below) = if model.is_real {
                    (WINDOW.1, GAP)
                } else {
                    (WINDOW.1 + GAP, 0)
                };
                let anchor = Rect::new(0.0, 0.0, 10.0, height as f32);
                let mut positioner = Positioner::menu(anchor, POPUP);
                positioner.offset = (0, below as i32);
                return Cmd::OpenPopup {
                    anchor: PopupAnchorPoint::Rect(anchor),
                    positioner,
                    view: Rc::new(|| parts(&["p1", "p2"], true)),
                };
            }
            Msg::Close => return model.popup.take().map_or(Cmd::None, Cmd::ClosePopup),
            Msg::Popup(PopupEvent::Opened(key)) => {
                model.popup = Some(key);
                model.log.lock().expect("log").push("opened".to_string());
            }
            Msg::Popup(_) => {
                model.popup = None;
                model.log.lock().expect("log").push("gone".to_string());
            }
            Msg::Did(what) => model.log.lock().expect("log").push(what),
        }
        Cmd::None
    };
    App::new(model, update, |model: &Model| {
        let is_known = |log: &Vec<String>| log.iter().any(|it| it == "w1 dragged");
        let takes_drops = !model.is_late || is_known(&model.log.lock().expect("log"));
        parts(&["w1", "w2", "w3"], takes_drops).on_key(|key| key.pressed.then_some(Msg::Open))
    })
    .with_autofocus_first(true)
    .on_popup(|event| Some(Msg::Popup(event)))
}

fn sheet() -> CompiledSheet {
    CompiledSheet::compile("button { min-width: 240px; min-height: 30px; }")
}

/// What the parts tell, with the popup open, of `steps`.
fn told(steps: impl IntoIterator<Item = ScriptStep<Msg>>) -> Vec<String> {
    told_of(false, steps)
}

/// The same, where a press on the window closes the popup if `is_menu`.
fn told_of(is_menu: bool, steps: impl IntoIterator<Item = ScriptStep<Msg>>) -> Vec<String> {
    told_by(Model::default(), is_menu, steps)
}

fn told_by(
    model: Model,
    is_menu: bool,
    steps: impl IntoIterator<Item = ScriptStep<Msg>>,
) -> Vec<String> {
    let log = model.log.clone();
    let open = [
        ScriptStep::Message(Msg::Open),
        ScriptStep::Advance(Duration::ZERO),
    ];
    let end = ScriptStep::Advance(Duration::from_millis(16));
    let steps = open.into_iter().chain(steps).chain([end]);
    app(model)
        .with_popups_dismissed_by_press(is_menu)
        .with_sheet(sheet())
        .with_fonts(FontDatabase::probe_only())
        .with_icons(IconTheme::with_name_and_roots("hicolor", Vec::new()))
        .run_offscreen(WINDOW, Rc::new(ManualClock::new()), steps.collect())
        .expect("it runs");
    let mut told = std::mem::take(&mut *log.lock().expect("log"));
    assert_eq!(told.remove(0), "opened");
    told
}

/// The popup is the only one there ever is.
fn on_popup() -> SurfaceTarget {
    let key = Arc::<Mutex<Option<PopupKey>>>::default();
    let keep = key.clone();
    let app = App::new(
        (),
        |_: &mut (), open: bool| {
            if !open {
                return Cmd::None;
            }
            let anchor = Rect::new(0.0, 0.0, 10.0, 10.0);
            Cmd::OpenPopup {
                anchor: PopupAnchorPoint::Rect(anchor),
                positioner: Positioner::menu(anchor, POPUP),
                view: Rc::new(|| button("p")),
            }
        },
        |_: &()| button("w"),
    )
    .on_popup(move |event| {
        if let PopupEvent::Opened(opened) = event {
            *keep.lock().expect("key") = Some(opened);
        }
        None
    });
    app.with_fonts(FontDatabase::probe_only())
        .with_icons(IconTheme::with_name_and_roots("hicolor", Vec::new()))
        .run_offscreen(
            WINDOW,
            Rc::new(ManualClock::new()),
            vec![
                ScriptStep::Message(true),
                ScriptStep::Advance(Duration::ZERO),
            ],
        )
        .expect("it runs");
    let key = key.lock().expect("key").expect("a popup");
    SurfaceTarget::Popup(key)
}

fn enter(target: SurfaceTarget, (x, y): (f64, f64)) -> ScriptStep<Msg> {
    let y = match target {
        SurfaceTarget::Window => y,
        SurfaceTarget::Popup(_) => y - f64::from(WINDOW.1 + GAP),
    };
    ScriptStep::Event(InputEvent::PointerEnter {
        x,
        y,
        serial: 1,
        target,
    })
}

fn to(x: f64, y: f64) -> ScriptStep<Msg> {
    ScriptStep::Event(InputEvent::PointerMotion { x, y, time_ms: 0 })
}

fn leave() -> ScriptStep<Msg> {
    ScriptStep::Event(InputEvent::PointerLeave)
}

fn press(button: u32, pressed: bool) -> ScriptStep<Msg> {
    ScriptStep::Event(InputEvent::PointerButton {
        button,
        pressed,
        serial: 2,
        time_ms: 0,
    })
}

const WIN: SurfaceTarget = SurfaceTarget::Window;

/// The first button of the window, dragged a little.
fn dragged() -> [ScriptStep<Msg>; 3] {
    [enter(WIN, FIRST), press(BTN_LEFT, true), to(70.0, 15.0)]
}

const DRAGGED: [&str; 3] = ["w1 hovered", "w1 dragged", "w1 entered"];

fn assert_told(steps: impl IntoIterator<Item = ScriptStep<Msg>>, expected: &[&str]) {
    let told = told(dragged().into_iter().chain(steps));
    assert_eq!(told[..3], DRAGGED);
    assert_eq!(told[3..], *expected);
}

/// It is dropped where the pointer is, and that is hovered then, and nothing else.
// Mutation checks: have the grab's surface have the motion as it came; do not move the hover at
// the release.
#[test]
fn a_drag_ends_on_the_other_surface() {
    let popup = on_popup();
    let steps = [
        leave(),
        enter(popup, IN_POPUP),
        to(60.0, 45.0),
        press(BTN_LEFT, false),
    ];
    let expected = [
        "w1 unhovered",
        "w1 left",
        "w1 hovered",
        "p1 entered",
        "p1 left",
        "p2 entered",
        "p2 got w1",
        "w1 ended true",
        "w1 unhovered",
        "p2 hovered",
    ];
    assert_told(steps, &expected);

    let steps = [
        enter(popup, IN_POPUP),
        press(BTN_LEFT, true),
        to(80.0, 15.0),
        leave(),
        enter(WIN, SECOND),
        press(BTN_LEFT, false),
        press(BTN_LEFT, true),
        press(BTN_LEFT, false),
    ];
    let expected = [
        "p1 hovered",
        "p1 dragged",
        "p1 entered",
        "p1 unhovered",
        "p1 left",
        "p1 hovered",
        "w2 entered",
        "w2 got p1",
        "p1 ended true",
        "p1 unhovered",
        "w2 hovered",
        // This press is beside the popup, which is all it is for.
        "gone",
    ];
    assert_eq!(told_of(true, steps), expected);
}

/// The same where the compositor leaves the pointer to the surface that was pressed, as it should.
// Mutation checks: look for targets on that surface alone; go by the window before the popup.
#[test]
fn a_drag_ends_on_the_other_surface_with_places_beyond_the_edge() {
    let popup = on_popup();
    // From the popup's own corner.
    let on_window = |(x, y): (f64, f64)| to(x, y - f64::from(WINDOW.1 + GAP));
    let release = || press(BTN_LEFT, false);
    let from_window = [to(IN_POPUP.0, IN_POPUP.1), release()];
    let expected = [
        "w1 left",
        "p1 entered",
        "p1 got w1",
        "w1 ended true",
        "w1 unhovered",
        "p1 hovered",
    ];
    assert_told(from_window, &expected);

    let start = || {
        [
            enter(popup, IN_POPUP),
            press(BTN_LEFT, true),
            to(80.0, 15.0),
        ]
    };
    // The compositor says where the pointer is after the release.
    let end = [
        on_window(SECOND),
        release(),
        leave(),
        enter(WIN, SECOND),
        press(BTN_LEFT, true),
        release(),
    ];
    let expected = [
        "p1 hovered",
        "p1 dragged",
        "p1 entered",
        "p1 left",
        "w2 entered",
        "w2 got p1",
        "p1 ended true",
        "p1 unhovered",
        "w2 hovered",
        "w2 unhovered",
        "w2 hovered",
        "w2 clicked",
    ];
    assert_eq!(told(start().into_iter().chain(end)), expected);

    // Between them, and beyond them all.
    for at in [IN_THE_GAP, (-40.0, -200.0)] {
        let end = [on_window(at), release(), leave()];
        let expected = [
            "p1 hovered",
            "p1 dragged",
            "p1 entered",
            "p1 left",
            "p1 ended false",
            "p1 unhovered",
        ];
        assert_eq!(told(start().into_iter().chain(end)), expected, "{at:?}");
    }

    // What it is over closes.
    let steps = [
        to(IN_POPUP.0, IN_POPUP.1),
        ScriptStep::Message(Msg::Close),
        ScriptStep::Advance(Duration::from_millis(16)),
        release(),
    ];
    assert_told(
        steps,
        &["w1 left", "p1 entered", "w1 ended false", "w1 unhovered"],
    );
}

/// A quick drag may be one motion long, before the app knows of it. What takes drops only from then
/// on has it all the same.
// Mutation check: go by the last motion alone.
#[test]
fn a_quick_drag_ends_where_the_pointer_is() {
    let model = Model {
        is_late: true,
        ..Model::default()
    };
    let steps = [
        enter(SurfaceTarget::Window, FIRST),
        press(BTN_LEFT, true),
        to(SECOND.0, SECOND.1),
        press(BTN_LEFT, false),
    ];
    let expected = [
        "w1 hovered",
        "w1 dragged",
        "w2 entered",
        "w2 got w1",
        "w1 ended true",
        "w1 unhovered",
        "w2 hovered",
    ];
    assert_eq!(told_by(model, false, steps), expected);
}

/// The compositor closes the popup when a button is released on nothing of the app.
#[test]
fn a_drag_ends_in_the_gap_or_outside() {
    let SurfaceTarget::Popup(key) = on_popup() else {
        unreachable!()
    };
    let gone = ScriptStep::Event(InputEvent::PopupDone(key));
    let expected = ["w1 unhovered", "w1 left", "gone", "w1 ended false"];
    let told = told(dragged().into_iter().chain([leave(), gone]));
    let mut have = told[3..].to_vec();
    let mut expected = expected.map(String::from).to_vec();
    have.sort();
    expected.sort();
    assert_eq!(have, expected);

    // The pointer comes back with the button still down.
    let steps = [
        leave(),
        enter(WIN, SECOND),
        press(BTN_LEFT, false),
        press(BTN_LEFT, true),
        press(BTN_LEFT, false),
    ];
    let expected = [
        "w1 unhovered",
        "w1 left",
        "w1 hovered",
        "w2 entered",
        "w2 got w1",
        "w1 ended true",
    ];
    let told = self::told(dragged().into_iter().chain(steps));
    assert_eq!(told[3..9], expected);
    assert_eq!(told[9..], ["w1 unhovered", "w2 hovered", "w2 clicked"]);
}

/// Whichever end of the drag it was, there is no more of it.
#[test]
fn a_drag_ends_with_the_popup() {
    let popup = on_popup();
    let close = || ScriptStep::Message(Msg::Close);
    let settle = || ScriptStep::Advance(Duration::from_millis(16));
    // The pointer is on the popup.
    let steps = [
        leave(),
        enter(popup, IN_POPUP),
        close(),
        settle(),
        enter(WIN, SECOND),
        press(BTN_LEFT, true),
        press(BTN_LEFT, false),
    ];
    let all = told(dragged().into_iter().chain(steps));
    let ends = all.iter().filter(|it| *it == "w1 ended false").count();
    assert_eq!(ends, 1, "{all:?}");
    assert_eq!(
        all.last().map(String::as_str),
        Some("w2 clicked"),
        "{all:?}"
    );
    assert!(!all.iter().any(|it| it.contains("got")), "{all:?}");

    // The drag began on it.
    let steps = [
        enter(popup, IN_POPUP),
        press(BTN_LEFT, true),
        to(80.0, 15.0),
        leave(),
        enter(WIN, SECOND),
        close(),
        settle(),
        press(BTN_LEFT, false),
        press(BTN_LEFT, true),
        press(BTN_LEFT, false),
    ];
    let all = told(steps);
    let after = all.iter().skip_while(|it| *it != "w2 entered").skip(1);
    let after: Vec<_> = after
        .map(String::as_str)
        .filter(|it| *it != "gone")
        .collect();
    assert_eq!(after, ["w2 left", "w2 hovered", "w2 clicked"]);

    // Neither end is on it.
    let steps = [close(), settle(), to(70.0, 45.0), press(BTN_LEFT, false)];
    let all = told(dragged().into_iter().chain(steps));
    let is_dropped = all.iter().any(|it| it == "w2 got w1");
    assert!(is_dropped, "{all:?}");
}

/// It is not a press beside the popup, and the drag goes on.
#[test]
fn a_second_button_does_not_end_a_drag() {
    let popup = on_popup();
    let steps = [
        enter(popup, IN_POPUP),
        press(BTN_LEFT, true),
        to(80.0, 15.0),
        leave(),
        enter(WIN, SECOND),
        press(BTN_RIGHT, true),
        press(BTN_RIGHT, false),
        press(BTN_LEFT, false),
    ];
    let told = told_of(true, steps);
    assert!(!told.iter().any(|it| it == "gone"), "{told:?}");
    assert_eq!(
        told.last().map(String::as_str),
        Some("w2 hovered"),
        "{told:?}"
    );
    assert!(told.iter().any(|it| it == "w2 got p1"), "{told:?}");
}

/// Nobody told of the release: the next press is a new one.
#[test]
fn a_release_that_was_missed_ends_the_drag() {
    let popup = on_popup();
    let steps = [
        leave(),
        enter(popup, IN_POPUP),
        press(BTN_LEFT, true),
        press(BTN_LEFT, false),
    ];
    let told = told(dragged().into_iter().chain(steps));
    let after = told.iter().skip_while(|it| *it != "p1 entered").skip(1);
    let expected = [
        "p1 left",
        "w1 ended false",
        "w1 unhovered",
        "p1 hovered",
        "p1 clicked",
    ];
    assert_eq!(after.collect::<Vec<_>>(), expected);
}

/// The drag is what it ends, and not the popup, and the release after it is nothing.
#[test]
fn escape_ends_the_drag_and_not_the_popup() {
    let popup = on_popup();
    let SurfaceTarget::Popup(_) = popup else {
        unreachable!()
    };
    let escape = || ScriptStep::Event(InputEvent::Key(Headless::key("Escape")));
    let keyboard = ScriptStep::Event(InputEvent::KeyboardEnter {
        serial: 1,
        target: popup,
    });
    let steps = [
        keyboard,
        leave(),
        enter(popup, IN_POPUP),
        escape(),
        press(BTN_LEFT, false),
        press(BTN_LEFT, true),
        press(BTN_LEFT, false),
        escape(),
    ];
    let told = told(dragged().into_iter().chain(steps));
    let after = told.iter().skip_while(|it| *it != "p1 entered").skip(1);
    let expected = [
        "p1 left",
        "w1 ended false",
        "w1 unhovered",
        "p1 hovered",
        "p1 clicked",
        "gone",
    ];
    assert_eq!(after.collect::<Vec<_>>(), expected);
}

fn wait_for(what: &str, log: &Mutex<Vec<String>>, mut is_so: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !is_so() {
        assert!(Instant::now() < deadline, "timed out: {what}: {log:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The same with the grab that a compositor has for the popup, at each scale.
// Mutation check: take the coordinates as they come.
#[test]
fn a_real_compositor_takes_the_drag_across() {
    for scale in [1.0, 1.25, 1.5] {
        let compositor = Compositor::spawn();
        let foreign = TestClient::map_toplevel(&compositor.socket, "other", "other");
        let model = Model {
            is_real: true,
            ..Model::default()
        };
        let log = model.log.clone();
        let socket = compositor.socket_path();
        std::thread::spawn(move || {
            let spec = SurfaceSpec {
                role: Role::Toplevel,
                size: WINDOW,
                title: "held-across".to_string(),
                app_id: "org.icedtea.HeldAcross".to_string(),
            };
            let window = Window::open_at_path(&socket, spec, sheet(), FontDatabase::new());
            app(model).run(window.expect("a window"))
        });
        let place = || {
            let windows = compositor.snapshot().windows;
            let ours = windows.iter().find(|it| it.title == "held-across")?;
            ours.focused.then_some(ours.geometry)
        };
        wait_for("the window", &log, || place().is_some());
        compositor.set_output_scale_for_test(scale);
        std::thread::sleep(Duration::from_millis(500));
        let corner = place().expect("the window");
        // Its parts are in the middle of what it was given. At their right end the popup is not over
        // them.
        let given = (corner.width, corner.height - TITLE_BAR_HEIGHT);
        let on_parts = |(x, y): (f64, f64)| {
            let free = (
                f64::from(given.0) - f64::from(WINDOW.0),
                f64::from(given.1) - f64::from(WINDOW.1),
            );
            (x + 180.0 + free.0 / 2.0, y + free.1 / 2.0)
        };
        let (first, second) = (on_parts(FIRST), on_parts(SECOND));
        let corner = (f64::from(corner.x), f64::from(corner.y + TITLE_BAR_HEIGHT));
        // In the pixels that windows are placed by.
        let (width, height) = compositor.output_size();
        let extent = |side: i32| (f64::from(side) / scale).round() as u32;
        let (width, height) = (extent(width), extent(height));
        let mut pointer = VirtualPointerClient::spawn(&compositor.socket);
        let mut keyboard = VirtualKeyboardClient::spawn(&compositor.socket);
        let mut go = |at: (f64, f64), press: Option<(u32, bool)>| {
            let (x, y) = (corner.0 + at.0, corner.1 + at.1);
            pointer.motion_absolute(x, y, width, height);
            pointer.frame();
            if let Some((button, is_pressed)) = press {
                pointer.button(button, is_pressed);
                pointer.frame();
            }
            pointer.pump();
            std::thread::sleep(Duration::from_millis(60));
        };
        let has = |what: &str| log.lock().expect("log").iter().any(|it| it == what);
        let clear = || log.lock().expect("log").clear();
        let (down, up) = (Some((BTN_LEFT, true)), Some((BTN_LEFT, false)));
        let mut open = |case: &str| {
            clear();
            wait_for(case, &log, || {
                keyboard.key_press(30);
                std::thread::sleep(Duration::from_millis(200));
                has("opened")
            });
            std::thread::sleep(Duration::from_millis(300));
            clear();
        };

        open("the popup");
        go(first, down);
        for at in [second, IN_THE_GAP, LOWER_IN_POPUP, IN_POPUP] {
            go(at, None);
        }
        go(IN_POPUP, up);
        wait_for("a drop on the popup", &log, || has("p1 got w1"));
        wait_for("its hover", &log, || has("p1 hovered"));
        assert!(!has("gone"), "{scale}: {log:?}");
        clear();
        go(IN_POPUP, down);
        for at in [LOWER_IN_POPUP, IN_POPUP, IN_THE_GAP, second] {
            go(at, None);
        }
        go(second, up);
        wait_for("a drop on the window", &log, || has("w2 got p1"));
        std::thread::sleep(Duration::from_millis(300));
        assert!(!has("gone"), "{scale}: {log:?}");
        assert!(!has("w2 clicked"), "{scale}: {log:?}");
        let last = log.lock().expect("log").last().cloned();
        assert_eq!(last.as_deref(), Some("w2 hovered"), "{scale}: {log:?}");

        // It is over a window of another program that this one is released.
        clear();
        go(LOWER_IN_POPUP, down);
        go(IN_POPUP, None);
        go(IN_THE_GAP, None);
        let windows = compositor.snapshot().windows;
        let other = windows.iter().find(|it| it.title == "other");
        let other = other.expect("the other window").geometry;
        let outside = (f64::from(other.x + 5), f64::from(other.y + 5));
        let outside = (outside.0 - corner.0, outside.1 - corner.1);
        assert!(
            outside.0 < 0.0 || outside.1 < -28.0,
            "{outside:?} {corner:?}"
        );
        go(outside, None);
        go(outside, up);
        wait_for("the end of the drag", &log, || {
            has("gone") || has("p2 ended false")
        });
        assert!(!has("w2 got p2") && !has("p1 got p2"), "{scale}: {log:?}");
        std::thread::sleep(Duration::from_millis(300));
        let is_open = !has("gone");
        // The window is as before.
        clear();
        go(first, None);
        go(first, down);
        go(first, up);
        wait_for("a click", &log, || has("w1 clicked"));

        if !is_open {
            open("the popup for Escape");
        }
        go(LOWER_IN_POPUP, down);
        go(IN_POPUP, None);
        go(second, None);
        wait_for("the drag", &log, || has("w2 entered"));
        let mut keyboard = VirtualKeyboardClient::spawn(&compositor.socket);
        keyboard.key_press(KEY_ESC);
        wait_for("the drag ends", &log, || has("p2 ended false"));
        go(second, up);
        std::thread::sleep(Duration::from_millis(200));
        assert!(!has("gone") && !has("w2 got p2"), "{scale}: {log:?}");
        drop(foreign);
    }
}
