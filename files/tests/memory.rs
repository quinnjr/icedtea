//! What the program keeps in memory of what it has shown.

mod support;

use std::time::{Duration, Instant};

use icedtea_harness::Compositor;
use icedtea_registry_schema::ColorScheme;
use support::{Files, LEFT, fill, until};

/// As many files as the design counts with.
const MANY: usize = 100_000;
/// For the folder to be there after its title.
const PAUSE: Duration = Duration::from_millis(500);

/// How much memory of its own the program has, in MiB, once it has less than `most`, or at last.
fn own_memory(files: &Files, most: u64) -> u64 {
    let status = format!("/proc/{}/status", files.child.id());
    let start = Instant::now();
    loop {
        let status = std::fs::read_to_string(&status).expect("its status");
        let mut lines = status.lines();
        let own = lines.find_map(|line| line.strip_prefix("RssAnon:"));
        let own = own.expect("a line").trim().trim_end_matches(" kB");
        let own = own.parse::<u64>().expect("a number") / 1024;
        // It is busy for a moment with what it has just been told.
        if own < most || start.elapsed() > Duration::from_secs(20) {
            return own;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// What the design allows for a window on a small folder, and on top of that for one with a hundred
/// thousand files. What it took to draw pictures as large as a 4K screen, and to sort, is given
/// back. After such a folder some 12 MiB stay in pieces, and are used again by the next.
// Mutation checks: do not start with `give_large_back`, or with `keep_small`.
#[test]
fn it_keeps_little_of_what_it_has_shown() {
    let compositor = Compositor::spawn();
    let mut files = Files::open(&compositor, ColorScheme::Dark, |home| {
        fill(home);
        std::fs::create_dir(home.join("Many")).expect("made");
        for at in 0..MANY {
            std::fs::write(home.join(format!("Many/file {at}.txt")), "").expect("written");
        }
    });
    let titled = |name: &str| {
        until(name, || {
            let window = compositor.snapshot().windows.into_iter().next()?;
            (window.title == name).then_some(())
        });
    };
    files.wait_for("item Pictures");
    let small = own_memory(&files, 60);
    assert!(small < 60, "{small} MiB for a small folder");

    files.click("item Pictures", LEFT, 2);
    titled("Pictures");
    for picture in ["beach-07.png", "evening.png", "lake.png"] {
        files.click(&format!("item {picture}"), LEFT, 1);
        std::thread::sleep(Duration::from_secs(1));
    }
    let shown = own_memory(&files, small + 10);
    assert!(
        shown < small + 10,
        "{shown} MiB after pictures, {small} before"
    );

    files.click("back", LEFT, 1);
    titled("Home");
    for time in 0..3 {
        files.click("item Many", LEFT, 2);
        titled("Many");
        // Until all of it was read and sorted.
        std::thread::sleep(Duration::from_secs(5));
        let many = own_memory(&files, small + 25);
        assert!(
            many < small + 25,
            "{many} MiB with many files, {small} without: {time}"
        );
        files.click("back", LEFT, 1);
        titled("Home");
        std::thread::sleep(PAUSE);
    }
}
