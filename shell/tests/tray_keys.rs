//! The notification area for the keyboard: the shell as it is installed, on a real compositor with
//! its real service on a bus, and with a daemon that says there is a laptop.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use icedtea_contract::system::{
    AUDIO_IFACE, AudioDevice, AudioState, BLUETOOTH_IFACE, BluetoothState, POWER_IFACE, PowerState,
    SYSTEM_BUS_NAME, SYSTEM_PATH,
};
use icedtea_harness::{
    Compositor, ScreencopyClient, SessionLockClient, TestClient, VirtualKeyboardClient,
    VirtualPointerClient,
};
use rustix::process::{Pid, Signal, kill_process};

mod support;
use support::TempDir;

const ESCAPE: u32 = 1;
const ENTER: u32 = 28;
const CTRL: u32 = 29;
const A: u32 = 30;
const B: u32 = 48;
const RIGHT: u32 = 106;
const DOWN: u32 = 108;
const SUPER: u32 = 125;
const MENU: u32 = 127;
const LEFT: u32 = 0x110;

macro_rules! device {
    ($name:ident, $state:ty, $iface:expr) => {
        struct $name($state);

        #[zbus::interface(name = $iface)]
        impl $name {
            fn get_state(&self) -> $state {
                self.0.clone()
            }
        }
    };
}
device!(Audio, AudioState, "org.icedtea.System.Audio");
device!(Power, PowerState, "org.icedtea.System.Power");
device!(Bluetooth, BluetoothState, "org.icedtea.System.Bluetooth");

/// The daemon, for as long as this is there.
fn system() -> icedtea_bus::Connection {
    assert_eq!(AUDIO_IFACE, "org.icedtea.System.Audio");
    assert_eq!(POWER_IFACE, "org.icedtea.System.Power");
    assert_eq!(BLUETOOTH_IFACE, "org.icedtea.System.Bluetooth");
    let audio = AudioState {
        available: true,
        outputs: vec![AudioDevice {
            name: "out".into(),
            volume: 45,
            is_default: true,
            ..AudioDevice::default()
        }],
        ..AudioState::default()
    };
    let power = PowerState {
        available: true,
        has_battery: true,
        percentage: 82,
        ..PowerState::default()
    };
    let bluetooth = BluetoothState {
        available: true,
        has_adapter: true,
        powered: true,
        ..BluetoothState::default()
    };
    let builder = zbus::connection::Builder::session()
        .serve_at(SYSTEM_PATH, Audio(audio))
        .serve_at(SYSTEM_PATH, Power(power))
        .serve_at(SYSTEM_PATH, Bluetooth(bluetooth))
        .name(SYSTEM_BUS_NAME);
    icedtea_bus::connect(builder).expect("a daemon")
}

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
    /// What the bar says of its last frame, and what the surface does.
    bar: PathBuf,
    area: PathBuf,
    /// Dropped, it is off the bus.
    _service: Box<dyn std::any::Any>,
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
        self.settle();
    }

    fn with(&mut self, modifier: u32, key: u32) {
        self.keyboard.key_down(modifier);
        self.keyboard.key_press(key);
        self.keyboard.key_up(modifier);
        self.settle();
    }

    fn settle(&mut self) {
        self.keyboard.pump();
        self.compositor.settle();
        self.window.pump();
    }

    fn wait_open(&mut self, case: &str) {
        self.wait(&format!("{case}: it opens"), |it| {
            !it.window.toplevel_has_keyboard()
        });
    }

    /// The window has the keyboard again, and keeps it.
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

    /// Where the middle of this is that is in the bar, which is at the bottom.
    fn on_bar(&self, id: &str) -> (f64, f64) {
        let report = std::fs::read_to_string(&self.bar).unwrap_or_default();
        let place = |id: &str| -> Vec<f64> {
            let start = format!("alloc {id} ");
            let line = report.lines().rev().find_map(|it| it.strip_prefix(&start));
            let numbers = line.expect("it is there").split_whitespace();
            numbers.filter_map(|it| it.parse().ok()).collect()
        };
        let (it, bar) = (place(id), place("bar"));
        let below = f64::from(self.compositor.output_size().1) - bar[3];
        (it[0] + it[2] / 2.0, below + it[1] + it[3] / 2.0)
    }

    /// What is on the screen above the bar, once that stays as it is.
    fn above_bar(&self) -> Vec<u8> {
        let mut client = ScreencopyClient::spawn(&self.compositor.socket);
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut last = Vec::new();
        loop {
            assert!(Instant::now() < deadline, "it moves all the time");
            let mut frame = client.capture();
            let rows = frame.height as usize - 80;
            frame.bytes.truncate(rows * frame.stride as usize);
            if frame.bytes == last {
                return last;
            }
            last = frame.bytes;
            std::thread::sleep(Duration::from_millis(150));
        }
    }

    fn point(&mut self, (x, y): (f64, f64)) {
        let (width, height) = self.compositor.output_size();
        self.pointer
            .motion_absolute(x, y, width as u32, height as u32);
        self.pointer.frame();
        self.pointer.pump();
        std::thread::sleep(Duration::from_millis(30));
    }

    fn button(&mut self, is_pressed: bool) {
        self.pointer.button(LEFT, is_pressed);
        self.pointer.frame();
        self.pointer.pump();
        self.settle();
    }

    /// The icons in the bar, from the left.
    fn in_bar(&self) -> Vec<String> {
        let report = std::fs::read_to_string(&self.bar).unwrap_or_default();
        let frame = report.rsplit("\nframe ").next().unwrap_or_default();
        let mut icons: Vec<(i32, String)> = frame
            .lines()
            .filter_map(|line| {
                let (name, place) = line.strip_prefix("alloc tray_icon_")?.split_once(' ')?;
                let x: f32 = place.split_whitespace().next()?.parse().ok()?;
                Some((x as i32, name.to_string()))
            })
            .collect();
        icons.sort();
        icons.into_iter().map(|(_, name)| name).collect()
    }

    fn wait_for_bar(&mut self, case: &str, expected: &[&str]) {
        self.wait(&format!("{case}: {expected:?} in the bar"), |it| {
            it.in_bar() == expected
        });
    }

    /// The keys that the window was told of since `before`, but for the modifiers.
    fn heard(&mut self, before: usize) -> Vec<u32> {
        self.window.pump();
        let keys = &self.window.keys_pressed()[before..];
        let is_other = |key: &&u32| ![SUPER, CTRL].contains(key);
        keys.iter().filter(is_other).copied().collect()
    }

    /// Until the compositor knows the shell, and that hears of the shortcut.
    fn wait_held(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            assert!(Instant::now() < deadline, "nothing is held");
            let before = self.window.keys_pressed().len();
            self.shell.signal(Signal::STOP);
            self.with(SUPER, B);
            self.type_keys(&[A]);
            let is_held = self.heard(before).is_empty();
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
}

fn start(home: &TempDir, compositor: &Compositor) -> Shell {
    let shell = Command::new(env!("CARGO_BIN_EXE_icedtea-shell"))
        .env("XDG_RUNTIME_DIR", icedtea_harness::runtime_dir())
        .env("WAYLAND_DISPLAY", &compositor.socket)
        .env("HOME", home.path())
        .env("XDG_DATA_HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env("XDG_DATA_DIRS", home.path())
        .env("ICEDTEA_REGISTRY_DB", home.path().join("registry.redb"))
        .env("ICEDTEA_PROBE_REPORT", home.path().join("report"))
        .env("RUST_LOG", "error")
        .spawn()
        .expect("the shell");
    Shell(shell)
}

fn desktop(home: &TempDir, hold: Duration) -> Desktop {
    let compositor = Compositor::spawn_with(move |state| state.set_start_menu_hold(hold));
    let service = icedtea_compositor::dbus::spawn_service(
        compositor.events.clone(),
        compositor.commands.clone(),
        crossbeam_channel::never(),
        compositor.wake_handle(),
    );
    let bar = home.path().join("report");
    let mut it = Desktop {
        shell: start(home, &compositor),
        keyboard: compositor.keyboard(),
        pointer: compositor.pointer(),
        window: TestClient::map_decorated_toplevel(&compositor.socket, "a", "A"),
        compositor,
        area: bar.with_extension("tray"),
        bar,
        _service: Box::new(service),
    };
    it.wait_for_bar("at first", &["sound", "battery"]);
    it.wait("the keyboard", |it| it.window.toplevel_has_keyboard());
    it
}

/// An icon in the bar is where the user leaves it, but for Escape: that ends the drag, and the
/// window hears nothing of it.
// Mutation checks: have the compositor send Escape on; have the bar go on with the drag.
fn when_an_icon_is_dragged(it: &mut Desktop) {
    for (is_escaped, after) in [(true, ["sound", "battery"]), (false, ["battery", "sound"])] {
        let before = it.window.key_events();
        let (from, to) = (it.on_bar("tray_icon_battery"), it.on_bar("tray_icon_sound"));
        it.point(from);
        it.button(true);
        for part in 1..=8 {
            let to = to.0 - 8.0;
            it.point((from.0 + (to - from.0) * f64::from(part) / 8.0, from.1));
        }
        std::thread::sleep(Duration::from_millis(200));
        if is_escaped {
            it.keyboard.key_press(ESCAPE);
        }
        it.button(false);
        let case = format!("a drag, Escape: {is_escaped}");
        it.wait_for_bar(&case, &after);
        std::thread::sleep(Duration::from_millis(500));
        it.settle();
        assert_eq!(it.in_bar(), after, "{case}");
        assert_eq!(it.window.key_events(), before, "{case}");
        assert!(it.window.toplevel_has_keyboard(), "{case}");
    }
    // As it was.
    let (from, to) = (it.on_bar("tray_icon_sound"), it.on_bar("tray_icon_battery"));
    it.point(from);
    it.button(true);
    for part in 1..=8 {
        let to = to.0 - 8.0;
        it.point((from.0 + (to - from.0) * f64::from(part) / 8.0, from.1));
    }
    it.button(false);
    it.wait_for_bar("back again", &["sound", "battery"]);
}

/// The shortcut opens it, and all that is typed from then on is for it, however long it takes to
/// come: icons are moved with it alone. It is gone with Escape, the shortcut again, or the shell,
/// and each time the window has the keyboard again, and every key that comes after.
// Mutation checks: hold nothing for it; do not answer the shortcut; leave the surface open for the
// second shortcut; do not tell the bar what was moved; have no ring after the popup.
#[test]
fn the_keyboard_has_the_notification_area_to_itself() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    private_bus::point_session_bus_at(&bus.address);
    let _system = system();
    let home = TempDir::new("tray-keys");
    // For a machine that is slow by itself.
    let mut it = desktop(&home, Duration::from_secs(10));
    it.wait_held();

    when_an_icon_is_dragged(&mut it);

    // To the second icon, and that behind the arrow.
    let before = it.window.keys_pressed().len();
    it.shell.signal(Signal::STOP);
    it.with(SUPER, B);
    it.type_keys(&[RIGHT]);
    it.with(CTRL, DOWN);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(it.heard(before), [0; 0], "all of it is early");
    it.shell.signal(Signal::CONT);
    it.wait_for_bar("all of it is early", &["sound"]);
    let area = std::fs::read_to_string(&it.area).expect("a report");
    assert!(area.contains("alloc tray_icon_battery "), "{area}");
    // It is still there. The icon has the keyboard, and goes back.
    it.with(CTRL, DOWN);
    it.wait_for_bar("back", &["sound", "battery"]);
    // Its popup takes the first Escape, as does the button that moves it, and the icon has its ring
    // again.
    let before_it = it.above_bar();
    for (key, what) in [(ENTER, "its popup"), (MENU, "its button")] {
        it.type_keys(&[key]);
        std::thread::sleep(Duration::from_millis(500));
        assert_ne!(it.above_bar(), before_it, "{what} is there");
        it.type_keys(&[ESCAPE]);
        let deadline = Instant::now() + Duration::from_secs(20);
        while it.above_bar() != before_it {
            assert!(Instant::now() < deadline, "{what}: it is not as it was");
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    std::thread::sleep(Duration::from_millis(500));
    it.window.pump();
    assert!(!it.window.toplevel_has_keyboard(), "the area is there");
    it.type_keys(&[ESCAPE]);
    it.wait_closed("Escape");
    it.type_keys(&[A]);
    assert_eq!(it.heard(before), [A], "Escape");

    // The shortcut on an open one, and once more before the shell has done anything.
    it.with(SUPER, B);
    it.wait_open("again");
    std::thread::sleep(Duration::from_millis(300));
    let before = it.window.keys_pressed().len();
    it.with(SUPER, B);
    it.type_keys(&[A]);
    it.wait_closed("the shortcut again");
    assert_eq!(it.heard(before), [A], "the shortcut again");
    let before = it.window.keys_pressed().len();
    it.shell.signal(Signal::STOP);
    it.with(SUPER, B);
    it.type_keys(&[RIGHT]);
    it.with(SUPER, B);
    it.type_keys(&[A]);
    it.shell.signal(Signal::CONT);
    std::thread::sleep(Duration::from_secs(1));
    it.wait_closed("twice at once");
    assert_eq!(it.heard(before), [A], "twice at once");

    // The start menu takes its place, and it takes the start menu's.
    it.with(SUPER, B);
    it.wait_open("before the menu");
    it.type_keys(&[SUPER]);
    std::thread::sleep(Duration::from_secs(1));
    it.with(SUPER, B);
    it.type_keys(&[RIGHT]);
    it.with(CTRL, DOWN);
    it.wait_for_bar("after the menu", &["sound"]);
    it.type_keys(&[ESCAPE]);
    it.wait_closed("after the menu");

    // The lock screen has the keyboard at once, and the area is not there after it.
    it.with(SUPER, B);
    it.wait_open("the lock");
    let mut locker = SessionLockClient::spawn(&it.compositor.socket);
    locker.lock();
    assert!(locker.wait_locked());
    let before = locker.key_events();
    it.with(SUPER, B);
    it.type_keys(&[A]);
    assert_eq!(locker.key_events(), before + 6, "the lock screen has them");
    let before = it.window.keys_pressed().len();
    locker.unlock();
    it.wait_closed("the lock");
    it.type_keys(&[A]);
    assert_eq!(it.heard(before), [A], "the lock");

    // The shell ends with it open.
    it.with(SUPER, B);
    it.wait_open("the shell ends");
    it.shell.signal(Signal::KILL);
    it.wait_closed("the shell ends");
    let before = it.window.keys_pressed().len();
    it.with(SUPER, B);
    it.type_keys(&[A]);
    assert_eq!(it.heard(before), [A], "without a shell nothing is held");

    // The next shell has it again.
    std::fs::remove_file(&it.bar).expect("the old report");
    it.shell = start(&home, &it.compositor);
    it.wait("the next shell", |it| !it.in_bar().is_empty());
    it.wait_held();
    it.with(SUPER, B);
    it.wait_open("the next shell");
    it.type_keys(&[ESCAPE]);
    it.wait_closed("the next shell");
}
