//! Keys that arrive together are still handled one after the other: the
//! second one sees what the app did with the first.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_harness::{Compositor, VirtualKeyboardClient};
use icedtea_ui::css::cascade::CompiledSheet;
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::builders::{box_, button};
use icedtea_ui::view::{App, Cmd, View};
use icedtea_ui::widgets::types::Orientation;
use icedtea_ui::window::keyboard::KeyEvent;
use icedtea_ui::window::{Role, SurfaceSpec, Window};
use xkbcommon::xkb::Keysym;

/// Linux input-event keycodes.
const KEY_ENTER: u32 = 28;
const KEY_A: u32 = 30;
const KEY_B: u32 = 48;

#[derive(Clone, Debug, PartialEq)]
enum Msg {
    Wake,
    Move,
    First,
    Second,
}

fn wait_for(what: &str, mut pred: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !pred() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `a` moves the focus to the second button, so the Enter right behind it
/// presses that one, not the one focused when both arrived.
#[test]
fn enter_goes_to_the_widget_the_key_before_it_focused() {
    let compositor = Compositor::spawn();
    let socket_path = compositor.socket_path().to_path_buf();
    let log: Arc<Mutex<Vec<Msg>>> = Arc::default();
    let frames = Arc::new(AtomicUsize::new(0));
    let slow = Arc::new(AtomicBool::new(false));

    let (log_in, frames_in, slow_in) = (log.clone(), frames.clone(), slow.clone());
    std::thread::spawn(move || {
        let spec = SurfaceSpec {
            role: Role::Toplevel,
            size: (240, 80),
            title: "input-order".to_string(),
            app_id: "org.icedtea.InputOrder".to_string(),
        };
        let sheet = CompiledSheet::compile("button { min-width: 100px; min-height: 30px; }");
        let Ok(window) = Window::open_at_path(&socket_path, spec, sheet, FontDatabase::new())
        else {
            return;
        };
        let _ = App::new(
            log_in,
            move |log: &mut Arc<Mutex<Vec<Msg>>>, msg: Msg| {
                log.lock().expect("log").push(msg.clone());
                match msg {
                    // Long enough for the keys behind this one to pile up.
                    Msg::Wake => {
                        slow_in.store(true, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(600));
                        Cmd::None
                    }
                    Msg::Move => Cmd::FocusId("second".to_owned()),
                    Msg::First | Msg::Second => Cmd::None,
                }
            },
            |_: &Arc<Mutex<Vec<Msg>>>| -> View<Msg> {
                box_(
                    Orientation::Vertical,
                    [
                        button("first").id("first").on_click(Msg::First),
                        button("second").id("second").on_click(Msg::Second),
                    ],
                )
                .on_key(|ev: &KeyEvent| match ev.keysym {
                    Keysym::a => Some(Msg::Move),
                    Keysym::b => Some(Msg::Wake),
                    _ => None,
                })
            },
        )
        .with_autofocus_first(true)
        .on_frame(move |_| {
            frames_in.fetch_add(1, Ordering::SeqCst);
        })
        .run(window);
    });

    wait_for("the app frames", || frames.load(Ordering::SeqCst) > 0);
    wait_for("the app has the keyboard focus", || {
        compositor
            .snapshot()
            .windows
            .iter()
            .any(|window| window.title == "input-order" && window.focused)
    });
    let mut keyboard = VirtualKeyboardClient::spawn(&compositor.socket);
    // A key sent before the app has heard of the keyboard is lost.
    wait_for("a key reaches the app", || {
        keyboard.key_press(KEY_B);
        std::thread::sleep(Duration::from_millis(100));
        slow.load(Ordering::SeqCst)
    });
    keyboard.key_press(KEY_A);
    keyboard.key_press(KEY_ENTER);

    let pressed = || {
        log.lock()
            .expect("log")
            .iter()
            .find(|msg| matches!(msg, Msg::First | Msg::Second))
            .cloned()
    };
    wait_for("a button is pressed", || pressed().is_some());
    assert_eq!(
        pressed(),
        Some(Msg::Second),
        "{:?}",
        log.lock().expect("log")
    );
}
