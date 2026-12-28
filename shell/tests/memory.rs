//! What the shell's memory comes to when its menu is opened again and again.

use std::path::Path;
use std::process::{Child, Command};
use std::time::Duration;

use icedtea_harness::{Compositor, VirtualKeyboardClient};

mod support;
use support::{StartMenu, TempDir, wait_for};

/// It ends with the test.
struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// What a process has in memory for itself, and how much of that is in the arenas of threads,
/// each in MiB, and how many arenas those are.
fn memory(pid: u32) -> (f64, f64, usize) {
    let maps = std::fs::read_to_string(format!("/proc/{pid}/smaps")).expect("its maps");
    let (mut all, mut arenas, mut count) = (0u64, 0u64, 0usize);
    let mut is_arena = false;
    for line in maps.lines() {
        let mut words = line.split_whitespace();
        let first = words.next().unwrap_or_default();
        if let Some((start, _)) = first.split_once('-') {
            let start = u64::from_str_radix(start, 16).expect("an address");
            let is_anonymous = line.split_whitespace().count() == 5;
            is_arena = is_anonymous && start % (64 << 20) == 0 && line.contains("rw-p");
            count += usize::from(is_arena);
        } else if first == "Anonymous:" {
            let kib: u64 = words.next().and_then(|n| n.parse().ok()).expect("a size");
            all += kib;
            arenas += if is_arena { kib } else { 0 };
        }
    }
    (all as f64 / 1024.0, arenas as f64 / 1024.0, count)
}

/// This many apps, each with an icon of its own.
fn settle_in(home: &Path, count: usize) {
    let apps = home.join("applications");
    std::fs::create_dir_all(&apps).expect("a dir");
    for n in 0..count {
        let icon = home.join(format!("app{n}.svg"));
        let hue = n * 360 / count;
        let drawn = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 48 48'>\
             <circle cx='24' cy='24' r='20' fill='hsl({hue}, 80%, 50%)'/></svg>"
        );
        std::fs::write(&icon, drawn).expect("an icon");
        let icon = icon.display();
        let entry = format!("[Desktop Entry]\nName=Some app {n}\nExec=app{n}\nIcon={icon}\n");
        std::fs::write(apps.join(format!("app{n}.desktop")), entry).expect("an entry");
    }
}

/// The menu takes tens of MiB. Once it is closed for good they are given back.
///
/// More `ROUNDS` and `--no-capture` make it a measurement.
// Mutation checks: do not start with `keep_small`; have `reap` not tell of the end.
#[test]
fn what_the_menu_took_is_given_back() {
    const ESCAPE: u32 = 1;
    let rounds = std::env::var("ROUNDS")
        .ok()
        .and_then(|n| n.parse::<u32>().ok());
    let home = TempDir::new("memory");
    settle_in(home.path(), 120);
    let compositor = Compositor::spawn();
    let report = home.path().join("report");
    let runtime = icedtea_harness::runtime_dir();
    let shell = Command::new(env!("CARGO_BIN_EXE_icedtea-shell"))
        .env("XDG_RUNTIME_DIR", runtime)
        .env("WAYLAND_DISPLAY", &compositor.socket)
        .env("HOME", home.path())
        .env("XDG_DATA_HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env("XDG_DATA_DIRS", home.path())
        .env("ICEDTEA_PROBE_REPORT", &report)
        // No bus, or it waits for a compositor there.
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .env("RUST_LOG", "error")
        .spawn()
        .expect("the shell");
    let shell = Killed(shell);
    let mut keyboard = VirtualKeyboardClient::spawn(&compositor.socket);
    let menu = StartMenu::new(&compositor, &report);
    let show = |when: &str| {
        let (all, arenas, count) = memory(shell.0.id());
        eprintln!("{when}: {all:.1} MiB, of these {arenas:.1} in {count} arenas");
    };
    std::thread::sleep(Duration::from_secs(2));
    show("at the start");
    let (at_start, ..) = memory(shell.0.id());
    let mut taken = 0.0;
    for round in 1..=rounds.unwrap_or(4) {
        menu.open(&format!("round {round}"));
        // S, O, M, E and a few steps.
        for key in [31, 24, 50, 18, 108, 108, 108] {
            keyboard.key_press(key);
            keyboard.pump();
            std::thread::sleep(Duration::from_millis(30));
        }
        // While it is open: what it leaves may be given back at any time after.
        // The most of any round: on a busy machine the search may not have run yet.
        taken = f64::max(taken, memory(shell.0.id()).0 - at_start);
        // The first one only clears the search.
        wait_for("the menu to close", || {
            keyboard.key_press(ESCAPE);
            keyboard.pump();
            std::thread::sleep(Duration::from_millis(100));
            (!menu.is_open()).then_some(())
        });
        if [1, 2, 3, 5, 10, 20, 30].contains(&round) || round % 20 == 0 {
            show(&format!("after {round}"));
        }
    }
    assert!(taken > 25.0, "the menu is to take much: {taken:.1}");
    wait_for("the memory to be given back", || {
        (memory(shell.0.id()).0 - at_start < 15.0).then_some(())
    });
    show("a while later");
}
