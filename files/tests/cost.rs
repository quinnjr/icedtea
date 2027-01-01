//! What it costs to show as many items as are shown at most. Not a limit, numbers to look at:
//! `--release --run-ignored only --no-capture`.

mod support;

use std::time::Duration;

use icedtea_harness::{Compositor, OutputChange, OutputManagerClient};
use icedtea_registry_schema::ColorScheme;
use support::{Files, LEFT};

const TIMES: usize = 40;
/// Longer than anything here is drawn for.
const PAUSE: Duration = Duration::from_millis(400);

/// How long the program was busy with each `step`: the middle one and the slowest in twenty.
fn measure(what: &str, files: &mut Files, mut step: impl FnMut(&mut Files, usize)) {
    let mut times: Vec<Duration> = (0..TIMES)
        .map(|n| {
            let before = files.busy();
            step(files, n);
            std::thread::sleep(PAUSE);
            files.busy() - before
        })
        .collect();
    times.sort();
    let (middle, slow) = (times[TIMES / 2], times[TIMES * 19 / 20]);
    eprintln!("{what}: {middle:.1?}, the slowest in twenty {slow:.1?}");
}

#[test]
#[ignore = "a measurement"]
fn what_a_full_folder_costs() {
    let count: usize =
        std::env::var("ITEMS").map_or(3000, |count| count.parse().expect("a number"));
    let compositor = Compositor::spawn();
    let mut files = Files::start(&compositor, ColorScheme::Dark, false, |home| {
        for n in 0..count {
            std::fs::write(home.join(format!("item {n}.txt")), "x").expect("written");
        }
    });
    std::thread::sleep(PAUSE * 8);
    let maximize = compositor.snapshot().windows[0].geometry.width as f32 - 60.0;
    files.click_at((maximize, -14.0), LEFT, 1);
    std::thread::sleep(PAUSE * 4);
    files.find(&compositor);
    for layout in ["icons", "details"] {
        if layout == "details" {
            // Its button, from the right as the bar is.
            files.click_at((maximize + 280.0 - 7.0, 23.0), LEFT, 1);
            std::thread::sleep(PAUSE * 4);
        }
        measure(&format!("{layout}, nothing"), &mut files, |_, _| ());
        files.point_at((400.0, 400.0));
        measure(
            &format!("{layout}, a notch of the wheel"),
            &mut files,
            |files, n| {
                files.turn(if n % 20 < 10 { 1 } else { -1 });
            },
        );
        for (at, x) in [400.0, 600.0].into_iter().enumerate() {
            files.point_at((x, 300.0 + 100.0 * at as f32));
            measure(
                &format!("{layout}, a click at {x}"),
                &mut files,
                |files, _| {
                    files.press(LEFT);
                },
            );
        }
        measure(&format!("{layout}, a new width"), &mut files, |_, n| {
            let size = OutputChange::Resize(1280 - (n as i32 % 2) * 40, 720);
            OutputManagerClient::apply(&compositor.socket, "HEADLESS-1", size);
        });
    }
}
