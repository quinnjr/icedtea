//! What a field copies is there for other programs, and the other way round, through the harness
//! compositor.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_harness::{Compositor, DataControlClient, VirtualKeyboardClient};
use icedtea_ui::css::cascade::CompiledSheet;
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::builders::entry;
use icedtea_ui::view::{App, Cmd};
use icedtea_ui::window::{Role, SurfaceSpec, Window};

const MIME: &str = "text/plain;charset=utf-8";
const KEY_TAB: u32 = 15;
const KEY_CTRL: u32 = 29;
const KEY_A: u32 = 30;
const KEY_C: u32 = 46;
const KEY_V: u32 = 47;
const KEY_END: u32 = 107;

/// Mutation checks: copy with the serial 0; ask ourselves for what we have; keep that when it is
/// another program's turn.
#[test]
fn a_field_shares_the_clipboard_with_other_programs() {
    let compositor = Compositor::spawn();
    let path = compositor.socket_path().to_path_buf();
    let texts: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = Arc::clone(&texts);
    std::thread::spawn(move || {
        let spec = SurfaceSpec {
            role: Role::Toplevel,
            size: (240, 60),
            title: "clipboard".to_string(),
            app_id: "org.icedtea.Clipboard".to_string(),
        };
        let sheet = CompiledSheet::compile("entry { min-width: 200px; min-height: 28px; }");
        let window =
            Window::open_at_path(&path, spec, sheet, FontDatabase::new()).expect("a window");
        let update = move |text: &mut String, new: String| {
            text.clone_from(&new);
            sink.lock().expect("lock").push(new);
            Cmd::None
        };
        let view = |text: &String| entry(text).on_change(str::to_owned);
        let _ = App::new(String::new(), update, view).run(window);
    });
    let mut keyboard = VirtualKeyboardClient::spawn(&compositor.socket);
    let mut other = DataControlClient::spawn(&compositor.socket);
    let last = || texts.lock().expect("lock").last().cloned();

    // It has the focus with the first Tab that it gets.
    let deadline = Instant::now() + Duration::from_secs(20);
    while last().is_none() {
        assert!(Instant::now() < deadline, "nothing can be typed");
        keyboard.key_press(KEY_TAB);
        keyboard.key_press(KEY_A);
        std::thread::sleep(Duration::from_millis(200));
    }
    let typed = last().expect("a text");
    let ctrl = |keyboard: &mut VirtualKeyboardClient, key| {
        keyboard.key_down(KEY_CTRL);
        keyboard.key_press(key);
        keyboard.key_up(KEY_CTRL);
    };
    let wait_for = |other: &mut DataControlClient, expected: &str| {
        let deadline = Instant::now() + Duration::from_secs(20);
        while last().as_deref() != Some(expected) {
            assert!(Instant::now() < deadline, "{expected}, not {:?}", last());
            other.pump();
            std::thread::sleep(Duration::from_millis(5));
        }
    };

    ctrl(&mut keyboard, KEY_A);
    ctrl(&mut keyboard, KEY_C);
    assert!(other.wait_until(DataControlClient::has_offer), "no offer");
    assert_eq!(other.read_offer_blocking(MIME), typed.as_bytes());

    keyboard.key_press(KEY_END);
    ctrl(&mut keyboard, KEY_V);
    let twice = typed.repeat(2);
    wait_for(&mut other, &twice);

    other.set_clipboard(MIME, b"xyz\n");
    // The application is told by the compositor before it gets the next key.
    ctrl(&mut keyboard, KEY_V);
    wait_for(&mut other, &format!("{twice}xyz"));
}
