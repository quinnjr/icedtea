//! What is typed before the start menu is there: the shell as it is installed, on a real
//! compositor with its real service on a bus. The shell is stopped for a while, as on a machine
//! that is slow.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use icedtea_harness::{
    Compositor, LayerPanelClient, TestClient, VirtualKeyboardClient, VirtualPointerClient,
};
use rustix::process::{Pid, Signal, kill_process};

mod support;
use support::TempDir;

const ESCAPE: u32 = 1;
const ENTER: u32 = 28;
const SUPER: u32 = 125;
const A: u32 = 30;
const B: u32 = 48;
const C: u32 = 46;
const D: u32 = 32;
const LEFT: u32 = 0x110;

/// It ends with the test.
struct Shell(Child);

impl Shell {
    fn signal(&self, signal: Signal) {
        kill_process(Pid::from_child(&self.0), signal).expect("a signal");
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Desktop {
    shell: Shell,
    keyboard: VirtualKeyboardClient,
    pointer: VirtualPointerClient,
    window: TestClient,
    compositor: Compositor,
    /// Where each app leaves its name when it is started.
    started: PathBuf,
}

impl Desktop {
    fn wait(&mut self, what: &str, is_so: impl Fn(&mut Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !is_so(self) {
            assert!(Instant::now() < deadline, "timed out: {what}");
            std::thread::sleep(Duration::from_millis(10));
            self.window.pump();
        }
    }

    fn type_keys(&mut self, keys: &[u32]) {
        for key in keys {
            self.keyboard.key_press(*key);
        }
        self.keyboard.pump();
        self.compositor.settle();
        self.window.pump();
    }

    fn wait_open(&mut self, case: &str) {
        self.wait(&format!("{case}: it opens"), |it| {
            !it.window.toplevel_has_keyboard()
        });
    }

    fn wait_closed(&mut self, case: &str) {
        let mut since = Instant::now();
        let deadline = since + Duration::from_secs(60);
        while since.elapsed() < Duration::from_millis(500) {
            assert!(Instant::now() < deadline, "timed out: {case}: it closes");
            std::thread::sleep(Duration::from_millis(10));
            self.window.pump();
            if !self.window.toplevel_has_keyboard() {
                since = Instant::now();
            }
        }
    }

    /// Until the compositor knows the shell, and that hears of the shortcut.
    fn wait_held(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            assert!(Instant::now() < deadline, "nothing is held");
            let before = self.window.keys_pressed().len();
            self.shell.signal(Signal::STOP);
            self.type_keys(&[SUPER, A]);
            let is_held = self.heard(before) == [SUPER];
            self.shell.signal(Signal::CONT);
            let until = Instant::now() + Duration::from_secs(11);
            while self.window.toplevel_has_keyboard() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
                self.window.pump();
            }
            if !self.window.toplevel_has_keyboard() {
                self.type_keys(&[ESCAPE]);
                self.wait_closed("the first one");
                if is_held {
                    return;
                }
            }
        }
    }

    /// The one app that was started since the last time.
    fn wait_started(&mut self, case: &str) -> String {
        let names = |dir: &Path| -> Vec<String> {
            let files = std::fs::read_dir(dir).expect("a dir").flatten();
            files
                .map(|file| file.file_name().to_string_lossy().into_owned())
                .collect()
        };
        self.wait(&format!("{case}: an app starts"), |it| {
            !names(&it.started).is_empty()
        });
        let [name] = <[String; 1]>::try_from(names(&self.started)).expect("one app");
        std::fs::remove_file(self.started.join(&name)).expect("it is there");
        name
    }

    /// What the window was told of since `before`.
    fn heard(&mut self, before: usize) -> Vec<u32> {
        self.window.pump();
        self.window.keys_pressed()[before..].to_vec()
    }

    /// The same, once the window has `last`: the shell may take a while to say whom the keys
    /// are for, and no menu may come and go meanwhile.
    fn heard_up_to(&mut self, before: usize, last: u32, case: &str) -> Vec<u32> {
        self.wait(&format!("{case}: the window has it"), |it| {
            it.heard(before).last() == Some(&last)
        });
        self.heard(before)
    }
}

/// Whoever types on after the shortcut for the start menu types into its search, however long it
/// takes to come. The search has all of it, in order, and the window has none of it. Enter and
/// Escape do what they do in a menu that was there before them. The shortcut once more closes the
/// menu, and what was typed in between is gone. So it is for a press.
// Mutation checks: hold nothing; hand over nothing; hand the keys to
// whoever says it is a menu; hold them for a menu that closes; do not drop them for the second
// Super, or for a press; have the shell not take its name, or not say what it did.
#[test]
fn what_is_typed_before_the_menu_is_there_is_for_its_search() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    private_bus::point_session_bus_at(&bus.address);
    let home = TempDir::new("ahead");
    let (apps, started) = (
        home.path().join("applications"),
        home.path().join("started"),
    );
    for dir in [&apps, &started] {
        std::fs::create_dir_all(dir).expect("a dir");
    }
    // Whatever gets lost, doubled or out of order finds another one.
    for name in [
        "abcd", "abc", "abd", "acd", "bcd", "ab", "cd", "bacd", "acbd", "abdc", "aabcd", "abcdd",
        "d",
    ] {
        let file = started.join(name);
        let entry = format!(
            "[Desktop Entry]\nType=Application\nName={name}\nExec=touch {}\n",
            file.display()
        );
        std::fs::write(apps.join(format!("{name}.desktop")), entry).expect("an entry");
    }
    let app_dir = apps.clone();
    let compositor = Compositor::spawn_with(move |state| {
        state.set_app_dirs(vec![app_dir]);
        // For a machine that is slow by itself.
        state.set_start_menu_hold(Duration::from_secs(10));
    });
    let (_service, _emitter) = icedtea_compositor::dbus::spawn_service(
        compositor.events.clone(),
        compositor.commands.clone(),
        crossbeam_channel::never(),
        compositor.wake_handle(),
    );
    let report = home.path().join("report");
    let shell = Command::new(env!("CARGO_BIN_EXE_icedtea-shell"))
        .env("XDG_RUNTIME_DIR", icedtea_harness::runtime_dir())
        .env("WAYLAND_DISPLAY", &compositor.socket)
        .env("HOME", home.path())
        .env("XDG_DATA_HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env("XDG_DATA_DIRS", home.path())
        .env("ICEDTEA_PROBE_REPORT", &report)
        .env("RUST_LOG", "error")
        .spawn()
        .expect("the shell");
    let mut it = Desktop {
        shell: Shell(shell),
        keyboard: VirtualKeyboardClient::spawn(&compositor.socket),
        pointer: VirtualPointerClient::spawn(&compositor.socket),
        window: TestClient::map_decorated_toplevel(&compositor.socket, "a", "A"),
        compositor,
        started,
    };
    it.wait("the bar", |_| {
        icedtea_ui::report::read(&report).is_ok_and(|it| it.contains("alloc bar "))
    });
    it.wait("the keyboard", |it| it.window.toplevel_has_keyboard());
    it.wait_held();

    let pause = Duration::from_millis(400);
    let word = [A, B, C, D];
    // The first time as well, when nothing of the menu has been read yet.
    for round in 0..3 {
        let case = format!("all of it is early, round {round}");
        let before = it.window.keys_pressed().len();
        it.shell.signal(Signal::STOP);
        it.type_keys(&[SUPER]);
        it.type_keys(&word);
        it.type_keys(&[ENTER]);
        std::thread::sleep(pause);
        assert_eq!(it.heard(before), [SUPER], "{case}");
        it.shell.signal(Signal::CONT);
        assert_eq!(it.wait_started(&case), "abcd", "{case}");
        it.wait_closed(&case);
        assert_eq!(it.heard(before), [SUPER], "{case}");
    }

    // At every moment of its way, and not stopped at all.
    for delay in [0, 5, 20, 50, 100, 200] {
        let case = format!("a key each {delay} ms");
        let before = it.window.keys_pressed().len();
        it.type_keys(&[SUPER]);
        for key in word {
            it.type_keys(&[key]);
            std::thread::sleep(Duration::from_millis(delay));
        }
        it.type_keys(&[ENTER]);
        assert_eq!(it.wait_started(&case), "abcd", "{case}");
        it.wait_closed(&case);
        assert_eq!(it.heard(before), [SUPER], "{case}");
    }

    // Escape before the menu is there, and the next one begins anew.
    let before = it.window.keys_pressed().len();
    it.shell.signal(Signal::STOP);
    it.type_keys(&[SUPER, A, B, ESCAPE]);
    std::thread::sleep(pause);
    it.shell.signal(Signal::CONT);
    it.wait_closed("Escape");
    assert_eq!(it.heard(before), [SUPER], "Escape");
    it.type_keys(&[SUPER]);
    it.type_keys(&word);
    it.type_keys(&[ENTER]);
    assert_eq!(it.wait_started("after Escape"), "abcd");
    it.wait_closed("after Escape");

    // Whoever pressed it by mistake presses Escape and types on: the window has all of that. The
    // menu may not have come by then, or be there for long.
    for delay in [0, 8, 20, 30, 60, 130] {
        for is_open in [false, true] {
            let case = format!("Escape and on, {delay} ms, {is_open}");
            if is_open {
                it.type_keys(&[SUPER]);
                it.wait_open(&case);
                std::thread::sleep(Duration::from_millis(300));
                it.type_keys(&[A, B]);
            }
            let before = it.window.keys_pressed().len();
            let first = if is_open { ESCAPE } else { SUPER };
            for key in [&[first, ESCAPE], &word[..]].concat() {
                it.keyboard.key_press(key);
                std::thread::sleep(Duration::from_millis(delay));
            }
            it.type_keys(&[]);
            it.wait_closed(&case);
            let heard = it.heard_up_to(before, D, &case);
            let typed = heard.strip_prefix(&[SUPER]).unwrap_or(&heard);
            // Whoever is slow presses the second Escape when the menu is gone.
            let typed = typed
                .strip_prefix(&[ESCAPE])
                .filter(|_| is_open)
                .unwrap_or(typed);
            assert_eq!(typed, word, "{case}");
        }
    }

    // The shortcut again. What comes after it is for the window, once the shell has closed it.
    let before = it.window.keys_pressed().len();
    it.shell.signal(Signal::STOP);
    it.type_keys(&[SUPER, A, B]);
    assert_eq!(it.heard(before), [SUPER], "Super, and again");
    it.type_keys(&[SUPER, C]);
    std::thread::sleep(pause);
    assert_eq!(it.heard(before), [SUPER], "Super, and again");
    it.shell.signal(Signal::CONT);
    std::thread::sleep(Duration::from_secs(1));
    it.wait_closed("Super, and again");
    it.type_keys(&[D]);
    let heard = it.heard_up_to(before, D, "Super, and again");
    assert_eq!(heard, [SUPER, C, D], "Super, and again");

    // Once more before the shell has done anything. The first two come to nothing.
    let before = it.window.keys_pressed().len();
    it.shell.signal(Signal::STOP);
    it.type_keys(&[SUPER, D, SUPER, D, SUPER]);
    it.type_keys(&word);
    it.type_keys(&[ENTER]);
    it.shell.signal(Signal::CONT);
    assert_eq!(it.wait_started("three times"), "abcd");
    it.wait_closed("three times");
    assert_eq!(it.heard(before), [SUPER], "three times");

    // The next one while the menu goes. Whether the shell has heard of the first by then or not,
    // it opens another.
    for delay in [0, 5, 20, 50, 100] {
        let case = format!("again after {delay} ms");
        it.type_keys(&[SUPER]);
        it.wait_open(&case);
        let before = it.window.keys_pressed().len();
        it.keyboard.key_press(SUPER);
        it.keyboard.pump();
        std::thread::sleep(Duration::from_millis(delay));
        for key in [&[SUPER], &word[..], &[ENTER]].concat() {
            it.keyboard.key_press(key);
        }
        it.type_keys(&[]);
        assert_eq!(it.wait_started(&case), "abcd", "{case}");
        it.wait_closed(&case);
        let heard = it.heard(before);
        assert!(heard.iter().all(|key| *key == SUPER), "{case}: {heard:?}");
    }

    // It is open, so this closes it.
    it.type_keys(&[SUPER]);
    it.wait_open("Super");
    std::thread::sleep(Duration::from_millis(300));
    it.shell.signal(Signal::STOP);
    it.type_keys(&[SUPER]);
    it.shell.signal(Signal::CONT);
    it.wait_closed("Super on an open menu");
    let before = it.window.keys_pressed().len();
    it.type_keys(&[A]);
    let heard = it.heard_up_to(before, A, "after it was closed");
    assert_eq!(heard, [A], "after it was closed");

    // A press on the window, which closes the menu that has yet to come.
    let before = it.window.keys_pressed().len();
    it.shell.signal(Signal::STOP);
    it.type_keys(&[SUPER, A, B]);
    let at = it.compositor.snapshot().windows[0].geometry;
    let (width, height) = it.compositor.output_size();
    let at = (f64::from(at.x + 60), f64::from(at.y + 60));
    it.pointer
        .motion_absolute(at.0, at.1, width as u32, height as u32);
    it.pointer.frame();
    for is_pressed in [true, false] {
        it.pointer.button(LEFT, is_pressed);
        it.pointer.frame();
    }
    it.pointer.pump();
    it.type_keys(&[C]);
    assert_eq!(it.heard(before), [SUPER, C], "a press");
    it.shell.signal(Signal::CONT);
    std::thread::sleep(Duration::from_secs(1));
    it.wait_closed("a press");

    // Another program with a menu of that name is in time, and gets nothing.
    let before = it.window.keys_pressed().len();
    it.shell.signal(Signal::STOP);
    it.type_keys(&[SUPER]);
    it.type_keys(&word[..2]);
    let name = icedtea_contract::LAUNCHER_NAMESPACE;
    let mut other = LayerPanelClient::map_for(&it.compositor.socket, name);
    assert!(other.wait_until(LayerPanelClient::panel_has_keyboard));
    it.type_keys(&word[2..]);
    it.type_keys(&[ENTER]);
    std::thread::sleep(pause);
    other.pump();
    it.shell.signal(Signal::CONT);
    assert_eq!(it.wait_started("another menu"), "abcd");
    other.pump();
    assert_eq!(other.keys_pressed(), [0; 0]);
    drop(other);
    it.wait_closed("another menu");
    assert_eq!(it.heard(before), [SUPER], "another menu");
}
