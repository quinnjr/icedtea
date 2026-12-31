//! What a field copies is there for other programs, and the other way round, through the harness
//! compositor.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_harness::{Compositor, DataControlClient, VirtualKeyboardClient};
use icedtea_ui::css::cascade::CompiledSheet;
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::builders::entry;
use icedtea_ui::view::{App, Cmd};
use icedtea_ui::window::{InputEvent, Role, SurfaceSpec, Window};
use rustix::event::{PollFd, PollFlags, Timespec};

const MIME: &str = "text/plain;charset=utf-8";
const KEY_TAB: u32 = 15;
const KEY_CTRL: u32 = 29;
const KEY_A: u32 = 30;
const KEY_C: u32 = 46;
const KEY_B: u32 = 48;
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
    // On a slow machine more than one of them is on its way. This comes after all of those.
    keyboard.key_press(KEY_B);
    let typed = loop {
        assert!(Instant::now() < deadline, "not all came: {:?}", last());
        match last() {
            Some(text) if text.ends_with('b') => break text,
            _ => std::thread::sleep(Duration::from_millis(5)),
        }
    };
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

/// What is pasted is what is there, not what we would have there; and if that is no text, nothing.
// Mutation checks: take ours for being offered for good, or never; ask for a text that is not
// there.
#[test]
fn what_is_pasted_is_what_is_on_offer() {
    let compositor = Compositor::spawn();
    let spec = SurfaceSpec {
        role: Role::Toplevel,
        size: (240, 60),
        title: "clipboard".to_string(),
        app_id: "org.icedtea.Clipboard".to_string(),
    };
    let sheet = CompiledSheet::compile("window { background-color: #fff; }");
    let path = compositor.socket_path();
    let mut window =
        Window::open_at_path(path, spec, sheet, FontDatabase::new()).expect("a window");
    window.render().expect("the first frame");
    let _keyboard = VirtualKeyboardClient::spawn(&compositor.socket);
    let _ = window.clipboard();
    let socket = compositor.socket.clone();
    let (ask, asked) = std::sync::mpsc::channel::<(&str, &[u8])>();
    let owner = std::thread::spawn(move || {
        let mut other = DataControlClient::spawn(&socket);
        loop {
            match asked.try_recv() {
                Ok((mime, text)) => other.set_clipboard(mime, text),
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(_) => return,
            }
            other.pump();
            std::thread::sleep(Duration::from_millis(2));
        }
    });
    let within = Duration::from_secs(5);
    let mut wait_for = |expected: Option<&str>| {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let _ = window.pump(Some(Duration::from_millis(20)));
            let started = Instant::now();
            // It is ours at once. But the compositor takes nothing with that serial, and says
            // so by the time that it has got to it.
            window.clipboard().copy("mine", 0);
            let mut is = window.clipboard().paste(within, 100);
            assert_eq!(is.as_deref(), Some("mine"));
            while is.as_deref() == Some("mine") {
                assert!(Instant::now() < deadline, "it is ours for good");
                let _ = window.pump(Some(Duration::from_millis(20)));
                is = window.clipboard().paste(within, 100);
            }
            if is.as_deref() == expected && window.clipboard().has_selection() {
                assert!(started.elapsed() < Duration::from_secs(1), "it waited");
                return;
            }
            assert!(Instant::now() < deadline, "{expected:?}, not {is:?}");
        }
    };
    ask.send(("UTF8_STRING", b"theirs")).expect("the other one");
    wait_for(Some("theirs"));
    ask.send(("image/png", b"a picture"))
        .expect("the other one");
    wait_for(None);
    ask.send(("text/plain", b"a text")).expect("the other one");
    wait_for(Some("a text"));
    drop(ask);
    owner.join().expect("the other one");
}

/// Whoever still reads what the window had is waited for when that goes, for a moment.
// Mutation check: do not wait.
#[test]
fn a_window_that_goes_waits_for_who_reads() {
    let compositor = Compositor::spawn();
    let spec = SurfaceSpec {
        role: Role::Toplevel,
        size: (240, 60),
        title: "clipboard".to_string(),
        app_id: "org.icedtea.Clipboard".to_string(),
    };
    let sheet = CompiledSheet::compile("window { background-color: #fff; }");
    let path = compositor.socket_path();
    let mut window =
        Window::open_at_path(path, spec, sheet, FontDatabase::new()).expect("a window");
    window.render().expect("the first frame");
    let mut keyboard = VirtualKeyboardClient::spawn(&compositor.socket);
    let deadline = Instant::now() + Duration::from_secs(20);
    let serial = loop {
        keyboard.key_press(KEY_A);
        let events = window.pump(Some(Duration::from_millis(20)));
        let mut serials = events
            .into_iter()
            .flatten()
            .filter_map(|event| match event {
                InputEvent::Key(key) => Some(key.serial),
                _ => None,
            });
        if let Some(serial) = serials.next() {
            break serial;
        }
        assert!(Instant::now() < deadline, "no key comes");
    };
    window.clipboard().copy(&"x".repeat(1024 * 1024), serial);
    let mut other = DataControlClient::spawn(&compositor.socket);
    assert!(other.wait_until(DataControlClient::has_offer), "no offer");
    let read = other.ask_for_offer(MIME);
    other.pump();
    // Until somebody writes, there is nobody to wait for.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let _ = window.pump(Some(Duration::from_millis(20)));
        let mut poll = [PollFd::new(&read, PollFlags::IN)];
        if matches!(
            rustix::event::poll(&mut poll, Some(&Timespec::default())),
            Ok(1..)
        ) {
            break;
        }
        assert!(Instant::now() < deadline, "nobody writes");
    }
    let begun = Instant::now();
    drop(window);
    let took = begun.elapsed();
    assert!(took >= Duration::from_millis(300) && took < Duration::from_secs(4));
    drop(read);
}
