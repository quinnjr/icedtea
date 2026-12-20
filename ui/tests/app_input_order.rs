//! Keys that arrive together are still handled one after the other: each one
//! sees what the app did with the one before it, and the window keeps up.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_harness::{Compositor, VirtualKeyboardClient, VirtualPointerClient};
use icedtea_ui::css::cascade::CompiledSheet;
use icedtea_ui::layout::Rect;
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::builders::{box_, button};
use icedtea_ui::view::{App, Cmd, PopupEvent, View};
use icedtea_ui::wayland::BTN_LEFT;
use icedtea_ui::widgets::types::Orientation;
use icedtea_ui::window::keyboard::KeyEvent;
use icedtea_ui::window::popup::{PopupAnchorPoint, Positioner};
use icedtea_ui::window::{Role, SurfaceSpec, Window};
use xkbcommon::xkb::Keysym;

/// Linux input-event keycodes.
const KEY_W: u32 = 17;
const KEY_O: u32 = 24;
const KEY_ENTER: u32 = 28;
const KEY_A: u32 = 30;
const KEY_S: u32 = 31;
const KEY_B: u32 = 48;

#[derive(Clone, Debug, PartialEq)]
enum Msg {
    /// `b`: be busy for long enough that the keys behind it pile up.
    Busy,
    /// `a`: move the focus to the second button.
    Move,
    /// `s`: take longer than a held key's repeat does.
    Step,
    /// `o`: open the popup, with one button until it is widened.
    Open,
    Opened,
    /// `w`, in the popup: give it a second button.
    Widen,
    First,
    Second,
}

struct TestApp {
    compositor: Compositor,
    keyboard: VirtualKeyboardClient,
    log: Arc<Mutex<Vec<Msg>>>,
    frames: Arc<AtomicUsize>,
}

fn wait_for(what: &str, mut pred: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !pred() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn buttons(count: usize) -> View<Msg> {
    let all = [("first", Msg::First), ("second", Msg::Second)];
    box_(
        Orientation::Vertical,
        all.into_iter()
            .take(count)
            .map(|(id, msg)| button(id).id(id).on_click(msg)),
    )
}

fn run(window: Window, log: Arc<Mutex<Vec<Msg>>>, frames: Arc<AtomicUsize>) {
    let rows = Rc::new(Cell::new(1));
    let app = App::new(
        log,
        move |log: &mut Arc<Mutex<Vec<Msg>>>, msg: Msg| {
            log.lock().expect("log").push(msg.clone());
            match msg {
                Msg::Busy => std::thread::sleep(Duration::from_millis(600)),
                Msg::Step => std::thread::sleep(Duration::from_millis(80)),
                Msg::Move => return Cmd::FocusId("second".to_owned()),
                Msg::Widen => rows.set(2),
                Msg::Open => {
                    let anchor = Rect::new(0.0, 0.0, 10.0, 10.0);
                    let rows = rows.clone();
                    return Cmd::OpenPopup {
                        anchor: PopupAnchorPoint::Rect(anchor),
                        positioner: Positioner::menu(anchor, (120, 80)),
                        // It has the keyboard while it is open.
                        view: Rc::new(move || {
                            buttons(rows.get()).on_key(|ev: &KeyEvent| match ev.keysym {
                                Keysym::b => Some(Msg::Busy),
                                Keysym::w => Some(Msg::Widen),
                                _ => None,
                            })
                        }),
                    };
                }
                Msg::Opened | Msg::First | Msg::Second => {}
            }
            Cmd::None
        },
        |_: &Arc<Mutex<Vec<Msg>>>| {
            buttons(2).on_key(|ev: &KeyEvent| match ev.keysym {
                Keysym::a => Some(Msg::Move),
                Keysym::b => Some(Msg::Busy),
                Keysym::o => Some(Msg::Open),
                Keysym::s => Some(Msg::Step),
                _ => None,
            })
        },
    );
    let _ = app
        .with_autofocus_first(true)
        .on_popup(|ev| matches!(ev, PopupEvent::Opened(_)).then_some(Msg::Opened))
        .on_frame(move |_| {
            frames.fetch_add(1, Ordering::SeqCst);
        })
        .run(window);
}

impl TestApp {
    /// Start the app, and leave it with the keyboard and nothing to do.
    fn start() -> TestApp {
        let compositor = Compositor::spawn();
        let socket_path = compositor.socket_path().to_path_buf();
        let log: Arc<Mutex<Vec<Msg>>> = Arc::default();
        let frames = Arc::new(AtomicUsize::new(0));
        let (log_in, frames_in) = (log.clone(), frames.clone());
        std::thread::spawn(move || {
            let spec = SurfaceSpec {
                role: Role::Toplevel,
                size: (240, 80),
                title: "input-order".to_string(),
                app_id: "org.icedtea.InputOrder".to_string(),
            };
            let sheet = CompiledSheet::compile("button { min-width: 100px; min-height: 30px; }");
            if let Ok(window) = Window::open_at_path(&socket_path, spec, sheet, FontDatabase::new())
            {
                run(window, log_in, frames_in);
            }
        });
        wait_for("the app frames", || frames.load(Ordering::SeqCst) > 0);
        wait_for("the app has the keyboard focus", || {
            compositor
                .snapshot()
                .windows
                .iter()
                .any(|window| window.title == "input-order" && window.focused)
        });
        let keyboard = VirtualKeyboardClient::spawn(&compositor.socket);
        let mut app = TestApp {
            compositor,
            keyboard,
            log,
            frames,
        };
        // A key sent before the app has heard of the keyboard is lost.
        wait_for("a key reaches the app", || {
            app.keyboard.key_press(KEY_S);
            std::thread::sleep(Duration::from_millis(100));
            app.count(&Msg::Step) > 0
        });
        app
    }

    fn count(&self, msg: &Msg) -> usize {
        let log = self.log.lock().expect("log");
        log.iter().filter(|have| *have == msg).count()
    }

    /// Return with the app busy, so that what is sent next arrives together.
    fn keep_busy(&mut self) {
        let before = self.count(&Msg::Busy);
        self.keyboard.key_press(KEY_B);
        wait_for("the app is busy", || self.count(&Msg::Busy) > before);
    }

    /// The button that was pressed, once one was.
    fn pressed(&self) -> Msg {
        wait_for("a button is pressed", || {
            self.count(&Msg::First) + self.count(&Msg::Second) > 0
        });
        if self.count(&Msg::Second) > 0 {
            Msg::Second
        } else {
            Msg::First
        }
    }
}

/// `a` moves the focus to the second button, so the Enter right behind it
/// presses that one, not the one focused when both arrived.
#[test]
fn enter_goes_to_the_widget_the_key_before_it_focused() {
    let mut app = TestApp::start();
    app.keep_busy();
    app.keyboard.key_press(KEY_A);
    app.keyboard.key_press(KEY_ENTER);
    assert_eq!(app.pressed(), Msg::Second, "{:?}", app.log);
}

/// The same for a click in a popup: `w` gives it a second button, which the
/// click right behind it already hits.
#[test]
fn a_click_hits_the_popup_row_the_key_before_it_added() {
    const TITLE_BAR_HEIGHT: i32 = 28;
    let mut app = TestApp::start();
    app.keyboard.key_press(KEY_O);
    wait_for("the popup opens", || app.count(&Msg::Opened) > 0);
    let window = app.compositor.snapshot().windows[0].geometry;
    let (width, height) = app.compositor.output_size();
    let mut pointer = VirtualPointerClient::spawn(&app.compositor.socket);
    // In the popup, below the one button it has and on the second to come: it
    // hangs off the window's first ten rows, and centres what it holds.
    let mut click = |app: &mut TestApp, with: Option<u32>| {
        pointer.motion_absolute(
            f64::from(window.x + 60),
            f64::from(window.y + TITLE_BAR_HEIGHT + 10 + 62),
            width as u32,
            height as u32,
        );
        pointer.frame();
        pointer.pump();
        if let Some(key) = with {
            app.keep_busy();
            app.keyboard.key_press(key);
            app.keyboard.pump();
        }
        pointer.button(BTN_LEFT, true);
        pointer.frame();
        pointer.button(BTN_LEFT, false);
        pointer.frame();
        pointer.pump();
    };
    click(&mut app, None);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(app.count(&Msg::First) + app.count(&Msg::Second), 0);
    click(&mut app, Some(KEY_W));
    assert_eq!(app.pressed(), Msg::Second, "{:?}", app.log);
}

/// Held down, a key that takes the app longer than its repeat interval leaves
/// one more waiting every time. The window is painted all the same.
#[test]
fn a_held_key_does_not_keep_the_window_from_painting() {
    let mut app = TestApp::start();
    app.keep_busy();
    // Enough to be at it still when the repeat sets in.
    let before = app.count(&Msg::Step);
    for _ in 0..15 {
        app.keyboard.key_press(KEY_S);
    }
    app.keyboard.key_down(KEY_S);
    wait_for("the key repeats", || app.count(&Msg::Step) > before + 20);
    let (frames, steps) = (app.frames.load(Ordering::SeqCst), app.count(&Msg::Step));
    wait_for("the key repeats on", || app.count(&Msg::Step) > steps + 10);
    let painted = app.frames.load(Ordering::SeqCst) - frames;
    app.keyboard.key_up(KEY_S);
    assert!(painted >= 3, "{painted} frames for ten steps");
    assert!(!app.compositor.snapshot().windows.is_empty());
}
