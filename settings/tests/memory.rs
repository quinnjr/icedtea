//! What the settings keep of the memory it took to make the small pictures of the wallpapers.

mod support;

use std::io::{BufRead as _, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::channel;
use std::time::Duration;

use icedtea_harness::Compositor;
use support::Reaper;

/// How much memory of its own the process has, in MiB.
fn own_memory(pid: u32) -> u64 {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).expect("its status");
    let own = status
        .lines()
        .find_map(|line| line.strip_prefix("RssAnon:"));
    let own = own.expect("a line").trim().trim_end_matches(" kB");
    own.parse::<u64>().expect("a number") / 1024
}

/// What the settings have in memory, in MiB, once they are open and have made `count` small
/// pictures of the wallpapers in `data`.
fn after_pictures(compositor: &Compositor, data: &Path, count: usize) -> u64 {
    let home = tempfile::tempdir().expect("a directory");
    let child = Command::new(env!("CARGO_BIN_EXE_icedtea-settings"))
        .args(["--page", "appearance"])
        .env("WAYLAND_DISPLAY", &compositor.socket)
        .env("XDG_RUNTIME_DIR", icedtea_harness::runtime_dir())
        .env("XDG_CONFIG_HOME", home.path())
        .env("XDG_DATA_HOME", home.path())
        .env("XDG_DATA_DIRS", data)
        .env("ICEDTEA_REGISTRY_DB", home.path().join("registry.redb"))
        .env("DBUS_SESSION_BUS_ADDRESS", icedtea_harness::NO_SUCH_BUS)
        .env("RUST_LOG", "icedtea_settings=debug")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let mut child = Reaper(child.expect("spawn the settings"));
    let log = BufReader::new(child.0.stdout.take().expect("piped"));
    let (tx, made) = channel();
    std::thread::spawn(move || {
        for line in log.lines().map_while(Result::ok) {
            if line.contains("small picture made") {
                let _ = tx.send(());
            }
        }
    });
    let _window = support::wait_for_window(compositor);
    for _ in 0..count {
        made.recv_timeout(Duration::from_secs(60)).expect("another");
    }
    // Until they are drawn, and what is no longer needed is freed.
    std::thread::sleep(Duration::from_secs(1));
    own_memory(child.0.id())
}

/// The wallpapers are as large as a 4K screen, 32 MiB each. What is kept of them is less than one.
// Mutation check: do not start with `give_large_back`.
#[test]
fn small_pictures_take_little_memory() {
    let compositor = Compositor::spawn();
    let data = tempfile::tempdir().expect("a directory");
    let without = after_pictures(&compositor, data.path(), 0);
    let assets = concat!(env!("CARGO_MANIFEST_DIR"), "/../session/assets/wallpapers");
    let dir = data.path().join("icedtea");
    std::fs::create_dir(&dir).expect("made");
    std::os::unix::fs::symlink(assets, dir.join("wallpapers")).expect("linked");
    // Those of one mode.
    let with = after_pictures(&compositor, data.path(), 3);
    assert!(with < without + 15, "{with} MiB, {without} without");
}
