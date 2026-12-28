//! The open Start menu as its screen gets another scale: the shell as it is installed, on a real
//! compositor with its real service on a bus.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use icedtea_harness::{
    Compositor, OutputChange, OutputManagerClient, TestClient, VirtualKeyboardClient,
    VirtualPointerClient,
};
use icedtea_shell::launcher_view::SURFACE_SIZE;

mod support;
use support::TempDir;

const LEFT: u32 = 0x110;
const RIGHT: u32 = 0x111;
const ESCAPE: u32 = 1;
const SUPER: u32 = 125;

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
    let report = icedtea_ui::report::read(report).ok()?;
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

fn wait(what: &str, mut is_so: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !is_so() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The output, and what of it is above the bar.
#[derive(Clone, Copy)]
struct Screen {
    size: (i32, i32),
    room: f64,
}

impl Screen {
    /// The height of the menu's surface.
    fn surface(self) -> f64 {
        self.room.min(f64::from(SURFACE_SIZE.1))
    }

    /// Where a point of the menu is.
    fn in_menu(self, (x, y): (f64, f64)) -> (f64, f64) {
        (x, self.room - self.surface() + y)
    }
}

struct Desktop {
    pointer: VirtualPointerClient,
    window: TestClient,
    compositor: Compositor,
    /// What the bar and the menu say of themselves.
    bar: std::path::PathBuf,
    menu: std::path::PathBuf,
}

impl Desktop {
    /// Give the output another scale, and wait until the bar is as it is to be then.
    fn scale(&self, scale: f64) -> Screen {
        let socket = &self.compositor.socket;
        let output = OutputManagerClient::outputs(socket).remove(0);
        OutputManagerClient::apply(socket, &output.name, OutputChange::Scale(scale));
        let size = self.compositor.output_size();
        wait("the bar", || {
            node(&self.bar, "bar").is_some_and(|it| (it[2] - f64::from(size.0)).abs() <= 2.0)
        });
        let height = node(&self.bar, "bar").expect("the bar")[3];
        let room = f64::from(size.1) - height;
        Screen { size, room }
    }

    fn click(&mut self, button: u32, (x, y): (f64, f64), Screen { size, .. }: Screen) {
        self.pointer
            .motion_absolute(x, y, size.0 as u32, size.1 as u32);
        self.pointer.frame();
        self.pointer.pump();
        std::thread::sleep(Duration::from_millis(100));
        for is_pressed in [true, false] {
            self.pointer.button(button, is_pressed);
            self.pointer.frame();
            self.pointer.pump();
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    fn click_start(&mut self, screen: Screen) {
        let (x, y) = middle(node(&self.bar, "start").expect("a button"));
        self.click(LEFT, (x, screen.room + y), screen);
    }

    fn open(&mut self, screen: Screen) {
        self.click_start(screen);
        wait("the menu", || {
            self.window.pump();
            !self.window.toplevel_has_keyboard()
                && node(&self.menu, "launcher_all_toggle").is_some()
        });
        self.wait_laid_out(screen);
    }

    fn wait_laid_out(&self, screen: Screen) {
        wait("it is laid out for the room that there is", || {
            node(&self.menu, "launcher_surface")
                .is_some_and(|it| (it[3] - screen.surface()).abs() <= 1.0)
        });
    }

    fn wait_closed(&mut self, why: &str) {
        wait(why, || {
            self.window.pump();
            self.window.toplevel_has_keyboard()
        });
    }

    /// Wait until the context menu of an app is there, or has gone.
    fn wait_context_menu(&self, is_there: bool) {
        let report = self.menu.with_extension("menus");
        wait(if is_there { "it opens" } else { "it goes" }, || {
            icedtea_ui::report::read(&report).is_ok_and(|lines| lines.is_empty() != is_there)
        });
    }

    fn assert_open(&mut self, when: &str) {
        std::thread::sleep(Duration::from_millis(700));
        self.window.pump();
        assert!(!self.window.toplevel_has_keyboard(), "{when}: it closed");
    }
}

/// The menu stays open, and is on the screen above the bar as a whole: a click on one of its
/// buttons that is aimed there arrives. The context menu of an app closes, as the app is
/// somewhere else then: Escape closes the menu itself.
// Mutation checks: have the compositor give a layer surface all the height that it asks for; have
// the menu take no notice of its size; have each frame of it be a change; leave the report of the
// last context menu.
#[test]
fn the_open_menu_is_on_the_screen_at_another_scale() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    private_bus::point_session_bus_at(&bus.address);
    let home = TempDir::new("menu-scale");
    let apps = home.path().join("applications");
    std::fs::create_dir_all(&apps).expect("a dir");
    for n in 10..50 {
        let entry = format!("[Desktop Entry]\nName=App {n}\nExec=true\n");
        std::fs::write(apps.join(format!("app{n}.desktop")), entry).expect("an entry");
    }
    let compositor = Compositor::spawn();
    let (_service, _emitter) = icedtea_compositor::dbus::spawn_service(
        compositor.events.clone(),
        compositor.commands.clone(),
        crossbeam_channel::never(),
        compositor.wake_handle(),
    );
    let pointer = VirtualPointerClient::spawn(&compositor.socket);
    let bar = home.path().join("report");
    let shell = Command::new(env!("CARGO_BIN_EXE_icedtea-shell"))
        .env("XDG_RUNTIME_DIR", icedtea_harness::runtime_dir())
        .env("WAYLAND_DISPLAY", &compositor.socket)
        .env("HOME", home.path())
        .env("XDG_DATA_HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env("XDG_DATA_DIRS", home.path())
        .env("ICEDTEA_PROBE_REPORT", &bar)
        .env("RUST_LOG", "error")
        .spawn()
        .expect("the shell");
    let _shell = Killed(shell);
    let mut keyboard = VirtualKeyboardClient::spawn(&compositor.socket);
    let window = TestClient::map_toplevel(&compositor.socket, "a", "A");
    let mut it = Desktop {
        pointer,
        window,
        compositor,
        menu: bar.with_extension("launchers"),
        bar,
    };
    for (before, after) in [(1.0, 1.5), (1.5, 1.0), (1.25, 1.5)] {
        let screen = it.scale(before);
        it.open(screen);
        let screen = it.scale(after);
        it.wait_laid_out(screen);
        it.window.pump();
        assert!(
            !it.window.toplevel_has_keyboard(),
            "{after}: the menu is open"
        );
        for id in ["launcher_top", "launcher_all_toggle", "launcher_user"] {
            let [x, y, w, h] = node(&it.menu, id).expect("in the menu");
            let is_in = x >= 0.0 && y >= 0.0 && x + w <= f64::from(screen.size.0);
            assert!(
                is_in && y + h <= screen.surface(),
                "{after}: {id} is at {x} {y} {w} {h}"
            );
        }
        let all = middle(node(&it.menu, "launcher_all_toggle").expect("a button"));
        it.click(LEFT, screen.in_menu(all), screen);
        wait("all apps", || node(&it.menu, "launcher_back").is_some());
        it.click_start(screen);
        it.wait_closed("the Start button closes it");
    }

    let screen = it.scale(1.0);
    it.open(screen);
    let shown = (10..50)
        .filter_map(|n| node(&it.menu, &format!("app_app{n}")))
        .filter(|[_, y, _, h]| y + h <= screen.surface() - 8.0);
    let lowest = shown.max_by(|a, b| a[1].total_cmp(&b[1])).expect("an app");
    assert!(lowest[1] > screen.surface() / 2.0, "{lowest:?}");
    let app = screen.in_menu(middle(lowest));
    it.click(RIGHT, app, screen);
    it.wait_context_menu(true);
    it.assert_open("a context menu");
    keyboard.key_press(ESCAPE);
    it.wait_context_menu(false);
    it.assert_open("the end of the context menu");
    it.click(RIGHT, app, screen);
    it.wait_context_menu(true);
    it.assert_open("another context menu");
    let screen = it.scale(1.5);
    it.wait_laid_out(screen);
    it.wait_context_menu(false);
    it.assert_open("another scale");
    keyboard.key_press(ESCAPE);
    it.wait_closed("Escape closes the menu, as nothing is open in it");

    // The menu goes with its context menu, of which the next one has nothing.
    let screen = it.scale(1.0);
    it.open(screen);
    it.click(RIGHT, app, screen);
    it.wait_context_menu(true);
    keyboard.key_press(SUPER);
    it.wait_closed("the shortcut closes both");
    it.open(screen);
    it.wait_context_menu(false);
    keyboard.key_press(ESCAPE);
    it.wait_closed("Escape closes the next one");
    it.window.detach();
}
