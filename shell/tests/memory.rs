//! What the shell's memory comes to when its menu is opened again and again.

use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use icedtea_harness::{Compositor, VirtualKeyboardClient, VirtualPointerClient};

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

fn wait_for<T>(what: &str, mut poll: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(found) = poll() {
            return found;
        }
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The middle of the node in the last frame of a report.
fn middle(report: &Path, id: &str) -> Option<(f64, f64)> {
    let report = std::fs::read_to_string(report).ok()?;
    let start = report.rfind("frame ")?;
    let line = report[start..].lines().find_map(|line| {
        let place = line.strip_prefix("alloc ")?.strip_prefix(id)?;
        place.strip_prefix(' ')
    })?;
    let mut place = line
        .split_whitespace()
        .filter_map(|n| n.parse::<f64>().ok());
    let mut next = || place.next();
    let (x, y, width, height) = (next()?, next()?, next()?, next()?);
    Some((x + width / 2.0, y + height / 2.0))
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

/// An app for each of the icons in `/usr/share/icons`, up to `count`.
fn settle_in(home: &Path, count: usize) {
    let apps = home.join("applications");
    std::fs::create_dir_all(&apps).expect("a dir");
    let mut from = vec![std::path::PathBuf::from("/usr/share/icons")];
    let mut icons = Vec::new();
    while let Some(at) = from.pop() {
        for file in std::fs::read_dir(&at).into_iter().flatten().flatten() {
            let path = file.path();
            if path.is_dir() {
                from.push(path);
            } else if path
                .extension()
                .is_some_and(|it| it == "svg" || it == "png")
            {
                icons.push(path);
            }
        }
    }
    icons.sort();
    icons.truncate(count);
    for n in 0..count {
        let icon = icons.get(n).map(|icon| icon.display().to_string());
        let icon = icon.unwrap_or_default();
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
        .env("XDG_DATA_DIRS", "/usr/share")
        .env("ICEDTEA_PROBE_REPORT", &report)
        // No bus, or it waits for a compositor there.
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .env("RUST_LOG", "error")
        .spawn()
        .expect("the shell");
    let shell = Killed(shell);
    let mut pointer = VirtualPointerClient::spawn(&compositor.socket);
    let mut keyboard = VirtualKeyboardClient::spawn(&compositor.socket);
    let (width, height) = compositor.output_size();
    wait_for("the bar", || middle(&report, "start"));
    let bar = 40.0;
    let menu = report.with_extension("launchers");
    let frames = || {
        let report = std::fs::read_to_string(&menu).unwrap_or_default();
        report.matches("frame ").count()
    };
    let show = |when: &str| {
        let (all, arenas, count) = memory(shell.0.id());
        eprintln!("{when}: {all:.1} MiB, of these {arenas:.1} in {count} arenas");
    };
    std::thread::sleep(Duration::from_secs(2));
    show("at the start");
    let (at_start, ..) = memory(shell.0.id());
    let start = middle(&report, "start").expect("it is laid out");
    for round in 1..=rounds.unwrap_or(4) {
        let before = frames();
        let y = f64::from(height) - bar + start.1;
        wait_for("the menu", || {
            pointer.motion_absolute(start.0, y, width as u32, height as u32);
            pointer.frame();
            pointer.button(0x110, true);
            pointer.frame();
            pointer.button(0x110, false);
            pointer.frame();
            pointer.pump();
            // A second click would close it.
            let is_open = (0..3000).any(|_| {
                std::thread::sleep(Duration::from_millis(1));
                frames() > before
            });
            is_open.then_some(())
        });
        // S, O, M, E and a few steps.
        for key in [31, 24, 50, 18, 108, 108, 108] {
            keyboard.key_press(key);
            keyboard.pump();
            std::thread::sleep(Duration::from_millis(30));
        }
        for _ in 0..2 {
            keyboard.key_press(ESCAPE);
            keyboard.pump();
            std::thread::sleep(Duration::from_millis(100));
        }
        if [1, 2, 3, 5, 10, 20, 30].contains(&round) || round % 20 == 0 {
            show(&format!("after {round}"));
        }
    }
    let taken = || memory(shell.0.id()).0 - at_start;
    assert!(taken() > 25.0, "the menu is to take much: {:.1}", taken());
    wait_for("the memory to be given back", || {
        (taken() < 15.0).then_some(())
    });
    show("a while later");
}
