//! What the compositor keeps of the memory it needed for a moment.

#[path = "support/binary.rs"]
mod binary;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use binary::{Killed, bus, command, wait_for};
use icedtea_harness::{OutputChange, OutputManagerClient, runtime_dir};
use icedtea_registry::{Registry, Store};

/// How much memory of its own the process has, in MiB.
fn own_memory(pid: u32) -> u64 {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).expect("its status");
    let own = status
        .lines()
        .find_map(|line| line.strip_prefix("RssAnon:"));
    let own = own.expect("a line").trim().trim_end_matches(" kB");
    own.parse::<u64>().expect("a number") / 1024
}

/// Each larger wallpaper takes the place of the one before, and what that one had is given back.
/// The last one is there twice, for the compositor and for its output: 28 MiB.
// Mutation check: do not start with `give_large_back`.
#[test]
fn a_wallpaper_that_is_replaced_gives_its_memory_back() {
    let dir = tempfile::tempdir().expect("a directory");
    let path = dir.path().join("own.png");
    let picture = image::GrayImage::from_fn(3840, 2160, |x, _| image::Luma([(x / 16) as u8]));
    picture.save(&path).expect("saved");
    let db = dir.path().join("registry.redb");
    {
        let store = Store::open(&db, icedtea_registry_schema::schema()).expect("a store");
        let registry = Registry::direct(Arc::new(Mutex::new(store)));
        let mut config = icedtea_registry_schema::default_config();
        config.appearance.wallpaper = Some(path.display().to_string());
        config.save(&registry).expect("saved");
    }
    let Some((_bus, address)) = bus() else {
        return;
    };
    let mut command = command(runtime_dir(), "headless", &address);
    command.env("ICEDTEA_REGISTRY_DB", &db);
    let compositor = Killed(command.spawn().expect("spawn the compositor"));
    let socket = wait_for("the socket", || {
        let names = std::fs::read_dir(runtime_dir()).ok()?;
        let mut names = names.filter_map(|entry| entry.ok()?.file_name().into_string().ok());
        let name = names.find(|name| name.starts_with("wayland-") && !name.ends_with(".lock"))?;
        // It is there before anyone listens at it.
        std::os::unix::net::UnixStream::connect(runtime_dir().join(&name)).ok()?;
        Some(name)
    });
    let output = wait_for("the output", || {
        OutputManagerClient::outputs(&socket).into_iter().next()
    });
    let pid = compositor.0.id();
    for (width, height) in [(1600, 900), (1920, 1080), (2240, 1260), (2560, 1440)] {
        OutputManagerClient::apply(&socket, &output.name, OutputChange::Resize(width, height));
        let needs = (width * height * 4 * 2) as u64 / (1024 * 1024);
        wait_for("the wallpaper", || (own_memory(pid) >= needs).then_some(()));
        std::thread::sleep(Duration::from_secs(1));
    }
    // What it no longer needs is freed after that, on a busy machine a good while after.
    let mut since = Instant::now();
    wait_for("the memory to be given back, for a second", || {
        let has = own_memory(pid);
        if !(28..42).contains(&has) {
            since = Instant::now();
        }
        (since.elapsed() >= Duration::from_secs(1)).then_some(())
    });
}
