//! Hover tooltips: when they show, when they go, and that the compositor
//! really has one on screen.

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use icedtea_harness::{Compositor, ScreencopyClient, VirtualPointerClient};
use icedtea_ui::anim::ManualClock;
use icedtea_ui::css::cascade::CompiledSheet;
use icedtea_ui::layout::{Align, Rect};
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::builders::{box_, button};
use icedtea_ui::view::{App, Cmd, Frames, ScriptStep, View};
use icedtea_ui::wayland::BTN_LEFT;
use icedtea_ui::widgets::Orientation;
use icedtea_ui::window::keyboard::{KeyEvent, Mods};
use icedtea_ui::window::pointer::{Scroll, ScrollSource};
use icedtea_ui::window::popup::{PopupAnchorPoint, PopupKey, Positioner};
use icedtea_ui::window::{InputEvent, LayerSpec, Role, SurfaceSpec, SurfaceTarget, Window};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};
use xkbcommon::xkb::Keysym;

const SIZE: (u32, u32) = (300, 120);

/// Two 100 px wide buttons; the tooltip is the one green thing there is.
fn sheet() -> CompiledSheet {
    CompiledSheet::compile(
        "window, box { background-color: #ffffff; } \
         button { min-width: 100px; min-height: 30px; background-color: #808080; } \
         tooltip.background { background-color: #00ff00; color: #00ff00; padding: 6px 10px; }",
    )
}

/// What takes the second button away.
const GONE: &str = "gone";

/// What has a popup open, in the corner.
const OPEN: &str = "open";

/// The model is the second button's tooltip, and there is no such button without one.
fn view(tip: &str) -> View<String> {
    box_(
        Orientation::Horizontal,
        [("a", "First"), ("b", tip)]
            .into_iter()
            .filter(|(_, tip)| *tip != GONE)
            .map(|(name, tip)| button(name).tooltip(tip).valign(Align::Center)),
    )
}

fn drawn(steps: Vec<ScriptStep<String>>) -> Frames {
    App::new(
        "Second".to_string(),
        |model: &mut String, msg: String| {
            if msg == OPEN {
                let corner = Rect::new(0.0, 0.0, 10.0, 10.0);
                return Cmd::OpenPopup {
                    anchor: PopupAnchorPoint::Rect(corner),
                    positioner: Positioner::menu(corner, (100, 30)),
                    view: Rc::new(|| button("c").tooltip("Inside")),
                };
            }
            *model = msg;
            Cmd::None
        },
        |tip| view(tip),
    )
    .with_sheet(sheet())
    .with_fonts(FontDatabase::new())
    .run_offscreen(SIZE, Rc::new(ManualClock::new()), steps)
    .expect("offscreen run")
}

/// The tooltip's box in `frame`: left, top, right, bottom.
fn tip(frames: &Frames, frame: usize) -> Option<(u32, u32, u32, u32)> {
    bounds(SIZE, |x, y| {
        matches!(frames.pixel(frame, x, y), Some((0, 255, 0, 255)))
    })
}

fn bounds(size: (u32, u32), is: impl Fn(u32, u32) -> bool) -> Option<(u32, u32, u32, u32)> {
    let mut found: Option<(u32, u32, u32, u32)> = None;
    for y in 0..size.1 {
        for x in 0..size.0 {
            if is(x, y) {
                let (l, t, r, b) = found.unwrap_or((x, y, x, y));
                found = Some((l.min(x), t.min(y), r.max(x), b.max(y)));
            }
        }
    }
    found
}

fn motion(x: f64) -> ScriptStep<String> {
    ScriptStep::Event(InputEvent::PointerMotion {
        x,
        y: 60.0,
        time_ms: 0,
    })
}

fn enter(x: f64) -> ScriptStep<String> {
    ScriptStep::Event(InputEvent::PointerEnter {
        x,
        y: 60.0,
        serial: 1,
        target: SurfaceTarget::Window,
    })
}

fn wait(ms: u64) -> ScriptStep<String> {
    ScriptStep::Advance(Duration::from_millis(ms))
}

// Mutation check: open without the delay, or restart it on every motion, and
// one of the first two frames differs.
#[test]
fn a_tooltip_shows_once_the_pointer_has_rested_on_the_widget() {
    let frames = drawn(vec![
        enter(60.0),
        wait(400),
        motion(70.0),
        ScriptStep::Capture,
        wait(200),
        ScriptStep::Capture,
        // On to the next: it waits its own turn.
        motion(230.0),
        ScriptStep::Capture,
        wait(600),
        ScriptStep::Capture,
        ScriptStep::Event(InputEvent::PointerLeave),
        ScriptStep::Capture,
        wait(600),
        ScriptStep::Capture,
    ]);
    assert_eq!(tip(&frames, 0), None, "not yet");
    let first = tip(&frames, 1).expect("the first button's");
    assert_eq!(tip(&frames, 2), None, "gone with the pointer");
    let second = tip(&frames, 3).expect("the second button's");
    assert!(second.0 > first.0, "under its own widget");
    assert!(first.1 > 70 && second.3 < SIZE.1, "{first:?} {second:?}");
    assert_eq!((tip(&frames, 4), tip(&frames, 5)), (None, None), "left");
}

/// A press, a key and a scroll each put it away, and it stays away until the
/// pointer has been elsewhere.
// Mutation check: drop an arm of `Tip::on_input` and its tooltip stays.
#[test]
fn input_puts_a_tooltip_away() {
    let press = |pressed| InputEvent::PointerButton {
        button: BTN_LEFT,
        pressed,
        serial: 2,
        time_ms: 0,
    };
    let key = InputEvent::Key(KeyEvent {
        keycode: 38,
        keysym: Keysym::a,
        utf8: Some("a".to_string()),
        base: Keysym::a,
        mods: Mods::empty(),
        consumed: Mods::empty(),
        pressed: true,
        repeat: false,
        serial: 0,
        time_ms: 0,
    });
    let scroll = InputEvent::Scroll(Scroll {
        dx: 0.0,
        dy: 10.0,
        source: ScrollSource::Wheel,
        stop: false,
        time_ms: 0,
    });
    for (what, events) in [
        ("press", vec![press(true), press(false)]),
        ("key", vec![key]),
        ("scroll", vec![scroll]),
    ] {
        let mut steps = vec![enter(60.0), wait(600), ScriptStep::Capture];
        steps.extend(events.into_iter().map(ScriptStep::Event));
        steps.extend([
            ScriptStep::Capture,
            wait(600),
            motion(62.0),
            ScriptStep::Capture,
            motion(230.0),
            motion(60.0),
            wait(600),
            ScriptStep::Capture,
        ]);
        let frames = drawn(steps);
        let shown: Vec<bool> = (0..4).map(|n| tip(&frames, n).is_some()).collect();
        assert_eq!(shown, [true, false, false, true], "{what}");
    }
}

/// A popup that closes leaves the pointer where it was, and that has not come to the widget anew:
/// what was put away before stays so. It does come anew from the popup.
// Mutation checks: have `is_beneath` be false, or leave out the press there; have `follow` do
// nothing there, or always keep the widget.
#[test]
fn a_popup_that_closes_brings_no_tooltip_back() {
    let press = |pressed| {
        ScriptStep::Event(InputEvent::PointerButton {
            button: BTN_LEFT,
            pressed,
            serial: 2,
            time_ms: 0,
        })
    };
    let say = |text: &str| ScriptStep::Message(text.to_string());
    let popup = PopupKey::from_raw(0);
    let close = || ScriptStep::Event(InputEvent::PopupDone(popup));
    let into_popup = || {
        ScriptStep::Event(InputEvent::PointerEnter {
            x: 5.0,
            y: 5.0,
            serial: 3,
            target: SurfaceTarget::Popup(popup),
        })
    };
    let leave = || ScriptStep::Event(InputEvent::PointerLeave);
    // The first button is there also when it is alone, in the middle.
    let shown = |during: Vec<ScriptStep<String>>| {
        let mut steps = vec![enter(110.0), wait(600), ScriptStep::Capture];
        steps.extend([press(true), press(false), say(OPEN), wait(600)]);
        steps.extend(during);
        steps.extend([ScriptStep::Capture, close(), wait(100), wait(600)]);
        steps.extend([ScriptStep::Capture, leave(), wait(100)]);
        steps.extend([enter(110.0), wait(600), ScriptStep::Capture]);
        let frames = drawn(steps);
        [0, 1, 2, 3].map(|n| tip(&frames, n).is_some())
    };
    assert_eq!(shown(vec![]), [true, false, false, true], "it stays");
    assert_eq!(
        shown(vec![
            leave(),
            into_popup(),
            wait(100),
            leave(),
            enter(110.0)
        ]),
        [true, false, true, true],
        "to the popup and back"
    );
    assert_eq!(
        shown(vec![motion(230.0), wait(100)]),
        [true, false, true, true],
        "to the other button"
    );
    assert_eq!(
        shown(vec![motion(230.0), press(true), press(false), wait(100)]),
        [true, false, false, true],
        "a click on the other button"
    );
    // The widget that the pointer was on is gone, and one that takes its place is another.
    let other = |then: Vec<ScriptStep<String>>| {
        let to_other = vec![motion(230.0), press(true), press(false), say(GONE)];
        shown(to_other.into_iter().chain(then).collect())
    };
    assert_eq!(other(vec![]), [true, false, false, true], "gone");
    assert_eq!(
        other(vec![wait(100), say("Third")]),
        [true, false, true, true],
        "another in its place"
    );

    // One in the popup goes when the pointer does, and comes when that is back.
    let frames = drawn(vec![
        enter(110.0),
        say(OPEN),
        into_popup(),
        wait(600),
        ScriptStep::Capture,
        leave(),
        enter(290.0),
        ScriptStep::Capture,
        into_popup(),
        wait(600),
        ScriptStep::Capture,
    ]);
    let is_up = [0, 1, 2].map(|n| tip(&frames, n).is_some());
    assert_eq!(is_up, [true, false, true], "in the popup");
}

/// An open tooltip follows its text, and goes when there is none.
#[test]
fn a_tooltip_follows_its_text() {
    let say = |text: &str| ScriptStep::Message(text.to_string());
    let frames = drawn(vec![
        enter(230.0),
        wait(600),
        ScriptStep::Capture,
        say("Second, with more to say"),
        ScriptStep::Capture,
        say(""),
        ScriptStep::Capture,
        // As wide as it gets, and still within the output.
        say(&"word ".repeat(40)),
        wait(600),
        ScriptStep::Capture,
        // Mutation check: wrap between words alone.
        say(&"W".repeat(100)),
        wait(600),
        ScriptStep::Capture,
    ]);
    let width = |n| tip(&frames, n).map(|(l, _, r, _)| r - l);
    assert!(width(1) > width(0), "{:?} {:?}", width(0), width(1));
    assert_eq!(width(2), None);
    let (left, top, right, bottom) = tip(&frames, 3).expect("the long one");
    assert!(right - left > 250 && bottom - top > 40, "wrapped");
    let (_, top, _, bottom) = tip(&frames, 4).expect("the one without a space");
    assert!(bottom - top > 40, "wrapped in the word");
}

/// A text of one line is one line in its tooltip, whatever fraction of a px it is as wide as.
// Mutation check: give the tooltip just the width that the layout had for its text.
#[test]
fn a_tooltip_is_as_wide_as_its_text() {
    let titles: Vec<String> = (1..30)
        .map(|n| format!("{}@icedtea-vm:~", &"vagrantilliquorum".repeat(2)[..n]))
        .collect();
    let mut steps = vec![enter(230.0), wait(600)];
    for title in &titles {
        steps.push(ScriptStep::Message(title.clone()));
        steps.push(ScriptStep::Capture);
    }
    let frames = drawn(steps);
    let height = |n| tip(&frames, n).map(|(_, top, _, bottom)| bottom - top);
    for (n, title) in titles.iter().enumerate() {
        assert_eq!(height(n), height(0), "{title}");
    }
    assert!(height(0).is_some_and(|height| height < 40), "one line");
}

/// Live, on a bar along the bottom edge, like the panel: the compositor flips
/// the tooltip above it, and it goes when the pointer leaves.
// Mutation check: place it with no constraint adjustment and it is cut off;
// drop the close in `update` and it stays.
#[test]
fn a_tooltip_on_a_bottom_bar_is_shown_above_it() {
    let compositor = Compositor::spawn();
    let socket_path = compositor.socket_path().to_path_buf();
    let frames = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&frames);
    std::thread::spawn(move || {
        let edge = zwlr_layer_surface_v1::Anchor::Bottom | zwlr_layer_surface_v1::Anchor::Left;
        let spec = SurfaceSpec {
            role: Role::Layer(LayerSpec {
                layer: zwlr_layer_shell_v1::Layer::Top,
                anchor: edge,
                margin: [0; 4],
                exclusive_zone: 40,
                keyboard: zwlr_layer_surface_v1::KeyboardInteractivity::None,
            }),
            size: (300, 40),
            title: "tooltip-bar".to_string(),
            app_id: "org.icedtea.TooltipBar".to_string(),
        };
        let window = Window::open_at_path(&socket_path, spec, sheet(), FontDatabase::new())
            .expect("a window");
        let _ = App::new(
            "Second".to_string(),
            |_: &mut String, _: String| Cmd::None,
            |tip| view(tip),
        )
        .on_frame(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
        })
        .run(window);
    });
    let deadline = Instant::now() + Duration::from_secs(20);
    let wait = |what: &str| {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(50));
    };
    while frames.load(Ordering::SeqCst) == 0 {
        wait("the bar");
    }
    let (width, height) = compositor.output_size();
    let (width, height) = (width as u32, height as u32);
    let mut pointer = VirtualPointerClient::spawn(&compositor.socket);
    let mut screen = ScreencopyClient::spawn(&compositor.socket);
    let mut shown = || {
        let frame = screen.capture();
        bounds((width, height), |x, y| {
            let rgb = icedtea_ui::shm::pixel_rgb(frame.format, &frame.bytes, frame.stride, x, y);
            rgb == Some((0, 255, 0))
        })
    };
    assert_eq!(shown(), None);
    let mut move_to = |x: f64, y: f64| {
        pointer.motion_absolute(x, y, width, height);
        pointer.frame();
        pointer.pump();
    };
    let tip = loop {
        // Again each time, in case the bar had yet to hear of the pointer.
        move_to(60.0, f64::from(height) - 25.0);
        if let Some(tip) = shown() {
            break tip;
        }
        wait("a tooltip");
    };
    let (_, top, _, bottom) = tip;
    assert!(
        bottom <= height - 40,
        "above its button: {bottom} of {height}"
    );
    assert!(bottom - top >= 20, "all of it");
    move_to(60.0, 20.0);
    while shown().is_some() {
        wait("the tooltip goes");
    }
}

/// Live: a tooltip that is up when the window takes another sheet has the colour and the size it
/// has in that.
// Mutation checks: leave out `sheet_changed`; paint it again, but do not open it again.
#[test]
fn an_open_tooltip_takes_another_sheet() {
    let compositor = Compositor::spawn();
    let socket_path = compositor.socket_path().to_path_buf();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let (inbox, sender) = icedtea_ui::view::Inbox::<bool>::new().expect("an inbox");
        tx.send(sender).expect("the test");
        let spec = SurfaceSpec {
            role: Role::Layer(LayerSpec {
                layer: zwlr_layer_shell_v1::Layer::Top,
                anchor: zwlr_layer_surface_v1::Anchor::Top | zwlr_layer_surface_v1::Anchor::Left,
                margin: [0; 4],
                exclusive_zone: 40,
                keyboard: zwlr_layer_surface_v1::KeyboardInteractivity::None,
            }),
            size: (300, 40),
            title: "tooltip-sheet".to_string(),
            app_id: "org.icedtea.TooltipSheet".to_string(),
        };
        let window = Window::open_at_path(&socket_path, spec, sheet(), FontDatabase::new())
            .expect("a window");
        let sheets = [
            Rc::new(sheet()),
            Rc::new(CompiledSheet::compile(
                "window, box { background-color: #ffffff; } \
                 button { min-width: 100px; min-height: 30px; background-color: #808080; } \
                 tooltip.background { background-color: #0000ff; color: #0000ff; \
                 padding: 20px 40px; }",
            )),
        ];
        let _ = App::new(
            false,
            |model: &mut bool, msg: bool| {
                *model = msg;
                Cmd::None
            },
            |_| {
                box_(
                    Orientation::Horizontal,
                    [button::<bool>("a").tooltip("First").valign(Align::Center)],
                )
            },
        )
        .with_inbox(inbox)
        .with_sheet_from(move |other| Rc::clone(&sheets[usize::from(*other)]))
        .run(window);
    });
    let sender = rx.recv().expect("the window's thread");
    let (width, height) = compositor.output_size();
    let (width, height) = (width as u32, height as u32);
    let mut pointer = VirtualPointerClient::spawn(&compositor.socket);
    let mut screen = ScreencopyClient::spawn(&compositor.socket);
    let mut shown = |wanted: (u8, u8, u8)| {
        let frame = screen.capture();
        bounds((width, height), |x, y| {
            let rgb = icedtea_ui::shm::pixel_rgb(frame.format, &frame.bytes, frame.stride, x, y);
            rgb == Some(wanted)
        })
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    let wait = |what: &str| {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(50));
    };
    while shown((128, 128, 128)).is_none() {
        wait("the bar");
    }
    let old = loop {
        pointer.motion_absolute(150.0, 20.0, width, height);
        pointer.frame();
        pointer.pump();
        if let Some(tip) = shown((0, 255, 0)) {
            break tip;
        }
        wait("a tooltip");
    };
    sender.send(true).expect("the window");
    let new = loop {
        if let Some(tip) = shown((0, 0, 255)) {
            break tip;
        }
        wait("the tooltip in the other sheet");
    };
    assert_eq!(shown((0, 255, 0)), None, "the old one is gone");
    let size = |(left, top, right, bottom): (u32, u32, u32, u32)| (right - left, bottom - top);
    let (old, new) = (size(old), size(new));
    assert_eq!((new.0 - old.0, new.1 - old.1), (60, 28), "{old:?} {new:?}");
}
