//! The pointer that the compositor draws, in the theme that the user has chosen.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_compositor::dbus::DbCommand;
use icedtea_harness::{Compositor, ScreencopyClient, VirtualPointerClient};
use icedtea_registry::{Registry, Store, Value};
use icedtea_registry_schema::themes;

/// An xcursor file with a square in each of `sizes`, all of `color`.
fn cursor(color: u32, sizes: &[u32]) -> Vec<u8> {
    const IMAGE: u32 = 0xfffd_0002;
    let count = sizes.len() as u32;
    let mut words = vec![0x7275_6358, 16, 0x1_0000, count];
    let mut at = 16 + 12 * count;
    for size in sizes {
        words.extend([IMAGE, *size, at]);
        at += 36 + size * size * 4;
    }
    for &size in sizes {
        words.extend([36, IMAGE, size, 1, size, size, 0, 0, 0]);
        words.extend(std::iter::repeat_n(color, (size * size) as usize));
    }
    words.into_iter().flat_map(u32::to_le_bytes).collect()
}

fn theme(icons: &Path, name: &str, file: &[u8]) {
    let cursors = icons.join(name).join("cursors");
    std::fs::create_dir_all(&cursors).expect("a theme");
    std::fs::write(cursors.join("left_ptr"), file).expect("a pointer");
}

/// How many pixels of what is captured are red, and how many blue.
fn wait_for(comp: &Compositor, wanted: (usize, usize), what: &str) {
    let mut screen = ScreencopyClient::spawn(&comp.socket);
    screen.with_cursor = true;
    let (width, height) = comp.output_size();
    let begun = Instant::now();
    loop {
        let frame = screen.capture();
        let all = (0..height as usize).flat_map(|y| (0..width as usize).map(move |x| (x, y)));
        let all: Vec<[u8; 3]> = all.map(|(x, y)| frame.rgb(x, y)).collect();
        let of = |color: [u8; 3]| all.iter().filter(|is| **is == color).count();
        let is = (of([255, 0, 0]), of([0, 0, 255]));
        if is == wanted {
            return;
        }
        assert!(begun.elapsed() < Duration::from_secs(10), "{what}: {is:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn point(comp: &Compositor) -> VirtualPointerClient {
    let mut pointer = VirtualPointerClient::spawn(&comp.socket);
    let (width, height) = comp.output_size();
    pointer.motion_absolute(200.0, 200.0, width as u32, height as u32);
    pointer.frame();
    comp.settle();
    pointer
}

/// It is there from the start, and changes where it is, without a motion. A theme that is gone,
/// broken or would hold up the compositor has the usual one instead.
// Mutation checks: do not say where the pointers are; leave it out in `apply_config`; go by the theme alone; take any theme; keep the
// old one if the new one is no good; leave it out in `use_runtime`.
#[test]
fn the_pointer_is_the_chosen_one_at_once() {
    let home = tempfile::tempdir().expect("a directory");
    let icons = home.path().join("icons");
    theme(&icons, "default", &cursor(0xff00_00ff, &[24, 48]));
    theme(&icons, "Red", &cursor(0xffff_0000, &[24, 48]));
    theme(&icons, "Broken", b"no pointer");
    theme(&icons, "Pipe", &cursor(0xffff_0000, &[24]));
    let pipe = icons.join("Pipe/cursors/text");
    let made = std::process::Command::new("mkfifo").arg(pipe).status();
    assert!(made.is_ok_and(|status| status.success()));
    // SAFETY: this is the only test of the program, and has no other thread yet.
    unsafe {
        // wlroots looks there only as it is told to.
        std::env::set_var("XDG_DATA_DIRS", home.path());
        std::env::set_var("XDG_DATA_HOME", home.path().join("none"));
        std::env::set_var("HOME", home.path().join("none"));
        std::env::remove_var("XCURSOR_PATH");
    }

    let store = Store::in_memory(icedtea_registry_schema::schema()).unwrap();
    let registry = Registry::direct(Arc::new(Mutex::new(store)));
    let ours = registry.clone();
    let comp = Compositor::spawn_with(move |state| {
        let (tx, rx) = crossbeam_channel::unbounded();
        state.set_config_reload_sender(tx);
        state.set_config_reload_receiver(rx);
        state.registry = Some(ours);
    });
    let _pointer = point(&comp);
    let (small, large) = (24 * 24, 48 * 48);
    wait_for(&comp, (0, small), "nothing is chosen");
    let name = |name: &str| Value::Str(name.to_string());
    for (key, value, wanted) in [
        (themes::CURSOR, name("Red"), (small, 0)),
        (themes::CURSOR_SIZE, Value::Uint(48), (large, 0)),
        (themes::CURSOR, name("Pipe"), (0, large)),
        (themes::CURSOR, name("Red"), (large, 0)),
        (themes::CURSOR, name("Broken"), (0, large)),
        (themes::CURSOR, name("Red"), (large, 0)),
        (themes::CURSOR, name("Gone"), (0, large)),
        (themes::CURSOR_SIZE, Value::Null, (0, small)),
    ] {
        registry.set(key, &value).expect("set");
        comp.send(DbCommand::ReloadConfig);
        wait_for(&comp, wanted, &format!("{key} {value:?}"));
    }
    drop(comp);

    let mut config = icedtea_registry_schema::default_config();
    config.themes.cursor = Some("Red".into());
    config.themes.cursor_size = Some(48);
    let comp = Compositor::spawn_configured(config);
    let _pointer = point(&comp);
    wait_for(&comp, (large, 0), "chosen before");
}
