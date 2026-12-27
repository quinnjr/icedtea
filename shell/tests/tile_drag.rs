//! A tile of the start menu, dragged to the place of another: the shell as it is installed, on a
//! real compositor.

mod support;

use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_harness::{Compositor, VirtualPointerClient};
use icedtea_registry_schema::TileGroup;
use support::{TempDir, middle};

const LEFT: u32 = 0x110;

/// It ends with the test.
struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for<T>(what: &str, mut found: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(found) = found() {
            return found;
        }
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The compositor takes the pointer from whoever has it start a drag, and the shell takes no drop
/// from it: a tile that is dragged so would be dropped nowhere.
// Mutation check: have `App::run` take the seat of its window for drags.
#[test]
fn a_tile_that_is_dragged_goes_to_the_place_of_another() {
    let home = TempDir::new("tiles");
    let apps = home.path().join("applications");
    std::fs::create_dir_all(&apps).expect("a dir");
    let ids = ["app0", "app1", "app2"].map(String::from);
    for id in &ids {
        let entry = format!("[Desktop Entry]\nName={id}\nExec=true\n");
        std::fs::write(apps.join(format!("{id}.desktop")), entry).expect("an entry");
    }
    let settings = home.path().join("registry.redb");
    {
        let schema = icedtea_registry_schema::schema();
        let store = icedtea_registry::Store::open(&settings, schema).expect("a store");
        let registry = icedtea_registry::Registry::direct(Arc::new(Mutex::new(store)));
        let mut config = icedtea_registry_schema::default_config();
        config.launcher.tile_groups = vec![TileGroup {
            name: "Mine".to_string(),
            ids: ids.to_vec(),
            size: 1,
        }];
        config.save(&registry).expect("saved");
    }
    let compositor = Compositor::spawn();
    let report = home.path().join("report");
    let shell = Command::new(env!("CARGO_BIN_EXE_icedtea-shell"))
        .env("XDG_RUNTIME_DIR", icedtea_harness::runtime_dir())
        .env("WAYLAND_DISPLAY", &compositor.socket)
        .env("HOME", home.path())
        .env("XDG_DATA_HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env("XDG_DATA_DIRS", home.path())
        .env("ICEDTEA_REGISTRY_DB", &settings)
        .env("ICEDTEA_PROBE_REPORT", &report)
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .env("RUST_LOG", "error")
        .spawn()
        .expect("the shell");
    let _shell = Killed(shell);
    let mut pointer = VirtualPointerClient::spawn(&compositor.socket);
    let (width, height) = compositor.output_size();
    let mut go = |(x, y): (f64, f64), button: Option<bool>| {
        pointer.motion_absolute(x, y, width as u32, height as u32);
        pointer.frame();
        if let Some(is_pressed) = button {
            pointer.button(LEFT, is_pressed);
            pointer.frame();
        }
        pointer.pump();
        std::thread::sleep(Duration::from_millis(100));
    };
    let menu = report.with_extension("launchers");
    let height = f64::from(height);
    let bar = f64::from(icedtea_shell::panel::BAR_HEIGHT);
    wait_for("the menu", || {
        let (x, y) = middle(&report, "start")?;
        go((x, height - bar + y), Some(true));
        go((x, height - bar + y), Some(false));
        // A second click would close it.
        (0..150).find_map(|_| {
            std::thread::sleep(Duration::from_millis(20));
            middle(&menu, "tile_app2")
        })
    });
    // It is laid out before it is on the screen.
    std::thread::sleep(Duration::from_secs(2));
    let top = height - bar - f64::from(icedtea_shell::launcher_view::SURFACE_SIZE.1);
    let at = |id: &str| {
        let (x, y) = middle(&menu, id).expect("a tile");
        (x, top + y)
    };
    let (from, to) = (at("tile_app2"), at("tile_app0"));
    assert!(to.0 < from.0, "{from:?} {to:?}");
    go(from, Some(true));
    for part in 1..=10 {
        let part = f64::from(part) / 10.0;
        let on = |from: f64, to: f64| from + (to - from) * part;
        go((on(from.0, to.0), on(from.1, to.1)), None);
    }
    go(to, Some(false));
    wait_for("the tile to be at the other's place", || {
        (at("tile_app2").0 < at("tile_app0").0).then_some(())
    });
}
