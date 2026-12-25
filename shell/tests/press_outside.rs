//! What a press does to the open menu: the shell as it is installed, on a real compositor with
//! its real service on a bus.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::path::Path;
use std::process::{Child, Command};
use std::sync::Arc;
use std::time::{Duration, Instant};

use icedtea_contract::Rectangle;
use icedtea_harness::{Compositor, TestClient, VirtualKeyboardClient, VirtualPointerClient};

mod support;
use support::TempDir;

const LEFT: u32 = 0x110;
const RIGHT: u32 = 0x111;
const MIDDLE: u32 = 0x112;
const ESCAPE: u32 = 1;

/// It ends with the test.
struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The box of the node in the last frame of a report: its left, top, width and height.
fn node(report: &Path, id: &str) -> Option<[f64; 4]> {
    let report = std::fs::read_to_string(report).ok()?;
    let start = report.rfind("frame ")?;
    let line = report[start..].lines().find_map(|line| {
        let place = line.strip_prefix("alloc ")?.strip_prefix(id)?;
        place.strip_prefix(' ')
    })?;
    let numbers = line.split_whitespace().filter_map(|n| n.parse().ok());
    numbers.collect::<Vec<f64>>().try_into().ok()
}

fn middle([x, y, width, height]: [f64; 4]) -> (f64, f64) {
    (x + width / 2.0, y + height / 2.0)
}

/// Two outputs beside each other, with the bar on the first, and a window that has the keyboard
/// whenever the menu has not.
struct Desktop {
    pointer: VirtualPointerClient,
    window: TestClient,
    compositor: Compositor,
}

impl Desktop {
    fn wait(&mut self, what: &str, is_so: impl Fn(&mut Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !is_so(self) {
            assert!(Instant::now() < deadline, "timed out: {what}");
            std::thread::sleep(Duration::from_millis(20));
            self.window.pump();
        }
    }

    fn go(&mut self, (x, y): (f64, f64)) {
        self.pointer.motion_absolute(x, y, 2560, 720);
        self.pointer.frame();
        self.pointer.pump();
        std::thread::sleep(Duration::from_millis(100));
    }

    fn button(&mut self, button: u32, is_pressed: bool) {
        self.pointer.button(button, is_pressed);
        self.pointer.frame();
        self.pointer.pump();
        std::thread::sleep(Duration::from_millis(30));
    }

    fn click(&mut self, button: u32, at: (f64, f64)) {
        self.go(at);
        self.button(button, true);
        self.button(button, false);
    }

    fn open(&mut self, start: (f64, f64), case: &str) {
        self.click(LEFT, start);
        self.wait(&format!("the menu before {case}"), |it| {
            !it.window.toplevel_has_keyboard()
        });
    }

    fn assert_closed(&mut self, case: &str) {
        self.wait(&format!("{case}: it closes"), |it| {
            it.window.toplevel_has_keyboard()
        });
        // Nor does it come again.
        std::thread::sleep(Duration::from_millis(300));
        self.window.pump();
        assert!(self.window.toplevel_has_keyboard(), "{case}: it is open");
    }

    fn assert_open(&mut self, case: &str) {
        std::thread::sleep(Duration::from_millis(500));
        self.window.pump();
        assert!(!self.window.toplevel_has_keyboard(), "{case}: it closed");
    }
}

/// A press outside the menu closes it, and is one on whatever it is on besides. Any button does
/// so, on either output, and also where the menu has its shadow. What begins in the menu does
/// not, nor does the wheel. The clipboard's popover closes for a press on the bar as well.
// Mutation checks: have no signal; go by the left button alone; take the shadow for the menu; go
// by the release; have a press on Start close it as well; leave the popover to its client; have
// a second button close it while the first is held; have the signal for a press in the menu, or
// in a menu of it.
#[test]
fn a_press_outside_the_menu_closes_it() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    private_bus::point_session_bus_at(&bus.address);
    let home = TempDir::new("outside");
    let apps = home.path().join("applications");
    std::fs::create_dir_all(&apps).expect("a dir");
    for n in 0..4 {
        let entry = format!("[Desktop Entry]\nName=App {n}\nExec=true\n");
        std::fs::write(apps.join(format!("app{n}.desktop")), entry).expect("an entry");
    }
    icedtea_harness::OUTPUTS.store(2, std::sync::atomic::Ordering::Relaxed);
    let compositor = Compositor::spawn();
    let (_service, _emitter) = icedtea_compositor::dbus::spawn_service(
        compositor.events.clone(),
        compositor.commands.clone(),
        Arc::default(),
        compositor.wake_handle(),
    );
    assert_eq!(compositor.output_size(), (1280, 720));
    // The bar comes where the pointer is.
    let mut pointer = VirtualPointerClient::spawn(&compositor.socket);
    pointer.motion_absolute(900.0, 300.0, 2560, 720);
    pointer.frame();
    pointer.pump();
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
    let _shell = Killed(shell);
    // Or the seat has no keyboard to give.
    let mut keyboard = VirtualKeyboardClient::spawn(&compositor.socket);
    let window = TestClient::map_decorated_toplevel(&compositor.socket, "a", "A");
    let mut it = Desktop {
        pointer,
        window,
        compositor,
    };
    it.wait("the bar", |_| {
        node(&report, "bar").is_some_and(|[_, _, width, _]| width >= 1270.0)
            && node(&report, "ws_1").is_some()
    });
    it.wait("the keyboard", |it| it.window.toplevel_has_keyboard());
    let bar = node(&report, "bar").expect("the bar");
    let on_bar = |id: &str| {
        let (x, y) = middle(node(&report, id).expect("on the bar"));
        (x, 720.0 - bar[3] + y)
    };
    let start = on_bar("start");
    let geometry = |it: &Desktop| it.compositor.snapshot().windows[0].geometry;
    // Have the window where the menu is not.
    let Rectangle { x, y, .. } = geometry(&it);
    it.go((f64::from(x + 40), f64::from(y + 10)));
    it.button(LEFT, true);
    it.go((840.0, 110.0));
    it.button(LEFT, false);
    let Rectangle { x, y, .. } = geometry(&it);
    assert_eq!((x, y), (800, 100), "it is dragged");
    let title = (840.0, 110.0);
    let in_window = (850.0, 150.0);
    let desktop = (1200.0, 30.0);
    let in_shadow = (652.0, 400.0);
    let on_other = (2000.0, 300.0);
    let in_menu = (400.0, 400.0);

    for (button, at, case) in [
        (LEFT, in_window, "the window"),
        (LEFT, desktop, "the desktop"),
        (RIGHT, desktop, "the right button"),
        (MIDDLE, in_window, "the middle button"),
        (LEFT, in_shadow, "the shadow"),
        (LEFT, on_other, "the other output"),
        (RIGHT, on_bar("clock"), "the clock"),
        (LEFT, start, "the Start button"),
    ] {
        it.open(start, case);
        let clicks = it.window.pointer_buttons().len();
        it.click(button, at);
        it.assert_closed(case);
        let is_told = it.window.pointer_buttons().len() > clicks;
        assert_eq!(is_told, at == in_window, "{case}: the window is clicked");
    }

    it.open(start, "a drag");
    it.go(title);
    it.button(LEFT, true);
    it.go((title.0 + 50.0, title.1 + 60.0));
    it.button(LEFT, false);
    it.assert_closed("a drag");
    let Rectangle { x, y, .. } = geometry(&it);
    assert_eq!((x, y), (850, 160), "the window is dragged");

    it.open(start, "another workspace");
    it.click(LEFT, on_bar("ws_1"));
    it.wait("another workspace", |it| {
        it.compositor.snapshot().active_workspace == 1
    });
    std::thread::sleep(Duration::from_millis(500));
    it.click(LEFT, on_bar("ws_0"));
    it.assert_closed("another workspace");

    it.open(start, "what leaves it open");
    it.go(in_menu);
    it.button(LEFT, true);
    it.go(desktop);
    it.button(RIGHT, true);
    it.button(RIGHT, false);
    it.button(LEFT, false);
    it.assert_open("a drag out of it");
    it.pointer.axis_discrete(0, 1);
    it.pointer.frame();
    it.pointer.pump();
    it.assert_open("the wheel outside");

    let menu = report.with_extension("launchers");
    let app = middle(node(&menu, "app_app0").expect("an app"));
    let app = (app.0, 720.0 - bar[3] - 624.0 + app.1);
    it.click(RIGHT, app);
    it.assert_open("a menu of it");
    // That there is one shows in that it takes this.
    keyboard.key_press(ESCAPE);
    it.assert_open("the end of a menu of it");
    it.click(RIGHT, app);
    it.assert_open("another menu of it");
    it.click(LEFT, desktop);
    it.assert_closed("another menu of it");

    let popover = report.with_extension("popups");
    let is_there = |_: &mut Desktop| std::fs::metadata(&popover).is_ok_and(|it| it.len() > 0);
    let clip = on_bar("clip");
    for (at, case) in [(on_bar("clock"), "the clock"), (clip, "its button")] {
        it.click(LEFT, clip);
        it.wait("the popover", is_there);
        std::thread::sleep(Duration::from_millis(300));
        it.click(LEFT, at);
        it.wait(case, |it| !is_there(it));
        std::thread::sleep(Duration::from_millis(500));
        assert!(!is_there(&mut it), "{case}: it is there again");
    }
}
