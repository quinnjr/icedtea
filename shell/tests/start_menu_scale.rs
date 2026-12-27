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

mod support;
use support::TempDir;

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

fn wait(what: &str, mut is_so: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !is_so() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn click(pointer: &mut VirtualPointerClient, (x, y): (f64, f64), (width, height): (i32, i32)) {
    pointer.motion_absolute(x, y, width as u32, height as u32);
    pointer.frame();
    pointer.pump();
    std::thread::sleep(Duration::from_millis(100));
    for is_pressed in [true, false] {
        pointer.button(0x110, is_pressed);
        pointer.frame();
        pointer.pump();
        std::thread::sleep(Duration::from_millis(30));
    }
}

/// The menu stays open, and is on the screen above the bar as a whole: a click on one of its
/// buttons that is aimed there arrives.
// Mutation check: have the compositor leave layer surfaces as they are when an output changes.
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
    let entry = "[Desktop Entry]\nName=App\nExec=true\n";
    std::fs::write(apps.join("app0.desktop"), entry).expect("an entry");
    let compositor = Compositor::spawn();
    let (_service, _emitter) = icedtea_compositor::dbus::spawn_service(
        compositor.events.clone(),
        compositor.commands.clone(),
        crossbeam_channel::never(),
        compositor.wake_handle(),
    );
    let mut pointer = VirtualPointerClient::spawn(&compositor.socket);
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
    let _keyboard = VirtualKeyboardClient::spawn(&compositor.socket);
    let mut window = TestClient::map_toplevel(&compositor.socket, "a", "A");
    let menu = report.with_extension("launchers");
    let output = OutputManagerClient::outputs(&compositor.socket).remove(0);
    for (before, after) in [(1.0, 1.5), (1.5, 1.0), (1.25, 1.5)] {
        let bar = |scale: f64| {
            let change = OutputChange::Scale(scale);
            OutputManagerClient::apply(&compositor.socket, &output.name, change);
            let size = compositor.output_size();
            wait("the bar", || {
                node(&report, "bar").is_some_and(|it| (it[2] - f64::from(size.0)).abs() <= 2.0)
            });
            (size, node(&report, "bar").expect("the bar")[3])
        };
        let start = |(width, height): (i32, i32), bar: f64| {
            let (x, y) = middle(node(&report, "start").expect("a button"));
            ((x, f64::from(height) - bar + y), (width, height))
        };
        let (size, height) = bar(before);
        let (at, size) = start(size, height);
        click(&mut pointer, at, size);
        wait("the menu", || {
            window.pump();
            !window.toplevel_has_keyboard() && node(&menu, "launcher_all_toggle").is_some()
        });

        let (size, height) = bar(after);
        let room = f64::from(size.1) - height;
        let surface = room.min(f64::from(icedtea_shell::launcher_view::SURFACE_SIZE.1));
        wait("it is laid out for the room that there is", || {
            node(&menu, "launcher_surface").is_some_and(|it| (it[3] - surface).abs() <= 1.0)
        });
        window.pump();
        assert!(!window.toplevel_has_keyboard(), "{after}: it is open");
        for id in ["launcher_top", "launcher_all_toggle", "launcher_user"] {
            let [x, y, w, h] = node(&menu, id).expect("in the menu");
            assert!(
                x >= 0.0 && y >= 0.0 && x + w <= f64::from(size.0) && y + h <= surface,
                "{after}: {id} is at {x} {y} {w} {h} in {surface}"
            );
        }
        let (x, y) = middle(node(&menu, "launcher_all_toggle").expect("a button"));
        click(&mut pointer, (x, room - surface + y), size);
        wait("all apps", || node(&menu, "launcher_back").is_some());

        let (at, size) = start(size, height);
        click(&mut pointer, at, size);
        wait("the window has the keyboard", || {
            window.pump();
            window.toplevel_has_keyboard()
        });
    }
    window.detach();
}
