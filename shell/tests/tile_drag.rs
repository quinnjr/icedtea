//! Tiles of the start menu, dragged to other places: the shell as it is installed, on a
//! real compositor.

mod support;

use std::path::Path;
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use icedtea_harness::{CapturedFrame, Compositor, VirtualKeyboardClient};
use icedtea_registry_schema::theme::channels;
use icedtea_registry_schema::{ColorScheme, TileGroup};
use icedtea_shell::launcher_view::{SURFACE_SIZE, TILE_HEIGHT_PX, TILE_PX};
use support::{StartMenu, TempDir, middle, pixel, same, wait_for, write_ppm};

const KEY_ESC: u32 = 1;

/// It ends with the test.
struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// How far the text and the icon of the tile around `at` stand out from it.
fn contrast(frame: &CapturedFrame, at: (f64, f64)) -> u32 {
    let (half_width, half_height) = (TILE_PX as u32 / 2 - 6, TILE_HEIGHT_PX as u32 / 2 - 6);
    let (left, top) = (at.0 as u32 - half_width, at.1 as u32 - half_height);
    let light = |x: u32, y: u32| {
        let (r, g, b) = pixel(frame, x, y).unwrap_or_default();
        u32::from(r) + u32::from(g) + u32::from(b)
    };
    let ground = light(left, top);
    let all = (0..2 * half_width).flat_map(|x| (0..2 * half_height).map(move |y| (x, y)));
    all.map(|(x, y)| light(left + x, top + y).abs_diff(ground))
        .max()
        .unwrap_or_default()
}

/// The compositor takes the pointer from whoever has it start a drag, and the shell takes no drop
/// from it: a tile that is dragged so would be dropped nowhere.
///
/// Meanwhile the tile is dimmed, and a line is where it will be. An Escape ends the drag, and only
/// the next one the menu.
///
/// With `ICEDTEA_PICTURES` set to a directory it leaves a picture of each drag there.
// Mutation checks: have the compositor start a drag for each of `App::run`'s; leave the rule of
// `.drop-before` out of `style.css`, that of `.drop-after`, or that of `.drag-source`; the group's
// grid only as wide as its tiles; have `ends_drag` say no.
#[test]
fn a_tile_that_is_dragged_goes_to_where_the_line_is() {
    for scheme in ColorScheme::ALL {
        drag_in(scheme);
    }
}

fn drag_in(scheme: ColorScheme) {
    let mode = scheme.name();
    let home = TempDir::new("tiles");
    let apps = home.path().join("applications");
    std::fs::create_dir_all(&apps).expect("a dir");
    // The first six are a group of two rows.
    let ids: Vec<String> = (0..8).map(|n| format!("app{n}")).collect();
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
        let group = |name: &str, ids: &[String]| TileGroup {
            name: name.to_string(),
            ids: ids.to_vec(),
            size: 1,
        };
        config.launcher.tile_groups = vec![group("Mine", &ids[..6]), group("Other", &ids[6..])];
        config.save(&registry).expect("saved");
    }
    let compositor = Compositor::spawn();
    // Plugged in later, it would have no key for the menu at first.
    let mut keyboard = VirtualKeyboardClient::spawn(&compositor.socket);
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
        .env("ICEDTEA_THEME", mode)
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .env("RUST_LOG", "error")
        .spawn()
        .expect("the shell");
    let _shell = Killed(shell);
    let menu = StartMenu::new(&compositor, &report);
    let height = f64::from(compositor.output_size().1);
    let bar = f64::from(icedtea_shell::panel::BAR_HEIGHT);
    let top = height - bar - f64::from(SURFACE_SIZE.1);
    let at = |n: usize| middle(&menu.report, &format!("tile_app{n}")).map(|(x, y)| (x, top + y));
    let all = || (0..8).map(at).collect::<Option<Vec<_>>>();
    // From where they are at first.
    let open = |step: &str| {
        menu.open(step);
        wait_for("the tiles on the screen", || {
            let (tiles, now) = (all()?, menu.capture());
            tiles
                .iter()
                .all(|tile| contrast(&now, *tile) > 100)
                .then_some((tiles, now))
        })
    };
    let [r, g, b] = channels(scheme.token("accent")).expect("a colour");
    let half = f64::from(TILE_PX) / 2.0;
    // Whether the line is at the left edge of the tile there, and at the right one.
    let lines = |frame: &CapturedFrame, (x, y): (f64, f64)| {
        [x - half + 2.0, x + half - 3.0].map(|x| {
            let there = pixel(frame, x as u32, y as u32);
            there.is_some_and(|there| same(there, (r, g, b)))
        })
    };
    let drag = |from: (f64, f64), to: (f64, f64)| {
        menu.go(from, Some(true));
        for part in 1..=10 {
            let part = f64::from(part) / 10.0;
            let on = |from: f64, to: f64| from + (to - from) * part;
            menu.go((on(from.0, to.0), on(from.1, to.1)), None);
        }
    };
    // Wait for one line, beside the tile `n` at the one side, and take a picture.
    let marked = |tiles: &[(f64, f64)], n: usize, side: [bool; 2], name: &str| {
        let frame = wait_for(&format!("{mode}: the line {name}"), || {
            let now = menu.capture();
            let mut all = tiles.iter().enumerate();
            all.all(|(it, at)| lines(&now, *at) == if it == n { side } else { [false; 2] })
                .then_some(now)
        });
        if let Some(dir) = std::env::var_os("ICEDTEA_PICTURES") {
            // The ring of the focus fades from the tile that is dragged.
            std::thread::sleep(Duration::from_millis(500));
            let picture = Path::new(&dir).join(format!("{mode}-{name}.ppm"));
            write_ppm(&menu.capture(), &picture);
        }
        frame
    };
    let near = |a: (f64, f64), b: (f64, f64)| (a.0 - b.0).abs() < 2.0 && (a.1 - b.1).abs() < 2.0;
    let (before, after) = ([true, false], [false, true]);

    let (tiles, rest) = open("the tiles");
    assert!(tiles[4].1 > tiles[3].1 && tiles[5].1 < tiles[6].1);
    // To its right neighbour's right half.
    drag(tiles[1], (tiles[2].0 + 30.0, tiles[2].1));
    let during = marked(&tiles, 2, after, "after");
    let (dimmed, full) = (contrast(&during, tiles[1]), contrast(&rest, tiles[1]));
    assert!(dimmed * 2 < full, "{mode}: {dimmed} of {full}");
    menu.go((tiles[2].0 + 30.0, tiles[2].1), Some(false));
    wait_for("the two to have changed places", || {
        (near(at(1)?, tiles[2]) && near(at(2)?, tiles[1])).then_some(())
    });
    // And back, to the left half of that.
    drag(tiles[2], (tiles[1].0 - 30.0, tiles[1].1));
    marked(&tiles, 1, before, "before");
    menu.go((tiles[1].0 - 30.0, tiles[1].1), Some(false));
    wait_for("the two to be where they were", || {
        (near(at(1)?, tiles[1]) && near(at(2)?, tiles[2])).then_some(())
    });
    // To the room after the last one of the second row, and let be.
    let room = (tiles[5].0 + 2.0 * half + 60.0, tiles[5].1);
    drag(tiles[0], room);
    marked(&tiles, 5, after, "end");
    keyboard.key_press(KEY_ESC);
    wait_for("the line to be gone", || {
        (lines(&menu.capture(), tiles[5]) == [false; 2]).then_some(())
    });
    menu.go(room, Some(false));
    assert!(menu.is_open(), "{mode}: the first Escape is for the drag");
    assert!(near(at(0).expect("a tile"), tiles[0]));
    keyboard.key_press(KEY_ESC);
    wait_for("the menu to be closed", || (!menu.is_open()).then_some(()));
    // To the end of the other group.
    let (tiles, _) = open("another drag");
    let room = (tiles[7].0 + 2.0 * half + 60.0, tiles[7].1);
    drag(tiles[0], room);
    marked(&tiles, 7, after, "other");
    menu.go(room, Some(false));
    wait_for("the tile to be the last of the other group", || {
        let (moved, last) = (at(0)?, at(7)?);
        (moved.0 > last.0 && near((last.0, moved.1), last)).then_some(())
    });
}
