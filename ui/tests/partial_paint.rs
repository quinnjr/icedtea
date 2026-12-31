//! What the compositor shows of an app that paints only what has changed is what it shows of one
//! that paints everything, at each scale of an output.
//!
//! The app also compares each of its own pictures and buffers with one that is made from nothing,
//! and is gone if one is another. That says nothing of what it told the compositor of them.

mod support;

use std::time::{Duration, Instant};

use icedtea_harness::{
    CapturedFrame, Compositor, OutputChange, OutputManagerClient, ScreencopyClient,
    VirtualPointerClient,
};
use icedtea_ui::gallery::all_icons_at;
use support::{pixel_at, probe_points_sized, spawn_gallery_painting, wait_for_gallery};

/// Once it has been the same for a while: on a busy machine the app may take longer to heed the
/// pointer than there is between two pictures.
fn settled(screencopy: &mut ScreencopyClient) -> CapturedFrame {
    let started = Instant::now();
    let (mut last, mut since) = (screencopy.capture(), started);
    loop {
        std::thread::sleep(Duration::from_millis(120));
        let next = screencopy.capture();
        if next.bytes != last.bytes {
            since = Instant::now();
        }
        let has_rested = since.elapsed() >= Duration::from_millis(700);
        if has_rested || started.elapsed() > Duration::from_secs(20) {
            return next;
        }
        last = next;
    }
}

/// What is on the output, at `scale`, with the pointer on each part of `widget` in turn and on
/// none.
fn shown(compositor: &Compositor, scale: f64, widget: &str, painting: &str) -> Vec<CapturedFrame> {
    let socket = compositor.socket_path();
    let socket = socket.file_name().expect("a name").to_string_lossy();
    let mut screencopy = ScreencopyClient::spawn(&socket);
    let mut pointer = VirtualPointerClient::spawn(&socket);
    let empty = screencopy.capture();
    let side = |side: u32| (f64::from(side) / scale) as u32;
    let size = (side(empty.width), side(empty.height));
    let mut to = |x: i32, y: i32| {
        pointer.motion_absolute(f64::from(x), f64::from(y), size.0, size.1);
        pointer.frame();
    };
    to(1, 1);
    let probe = (empty.width - 3, empty.height / 2);
    let empty = pixel_at(&empty, probe.0, probe.1).expect("it is on the output");
    let points = probe_points_sized("light", widget, size);
    let gallery = spawn_gallery_painting(&socket, "light", widget, size, painting);
    let _ = wait_for_gallery(&gallery, &mut screencopy, probe, empty);

    // An icon that is late may come after any rest: it is tried again after up to 25 s.
    // Those of the scale that it starts with do not count.
    let has_icons = gallery.wait_msg(&all_icons_at(scale), Duration::from_secs(120));
    assert!(has_icons, "{widget} still waits for an icon at {scale}");

    let mut frames = vec![settled(&mut screencopy)];
    for point in points.iter().take(4) {
        // On the way there, as fast as a hand is.
        for step in (0..=60).rev().step_by(4) {
            to(point.x + step, point.y + step / 4);
            std::thread::sleep(Duration::from_millis(5));
        }
        frames.push(settled(&mut screencopy));
        to(1, 1);
        frames.push(settled(&mut screencopy));
    }
    let end = gallery.ended();
    assert!(end.is_none(), "{widget} is gone with {end:?}");
    frames
}

// This compositor copies a buffer and gives it back at once, so there is never a second one here.
// `view::app::comparison` has those.
// Mutation check: damage only half of each part.
#[test]
fn the_compositor_shows_all_that_has_changed() {
    let compositor = Compositor::spawn();
    let socket = compositor.socket_path();
    let socket = socket.file_name().expect("a name").to_string_lossy();
    let outputs = OutputManagerClient::outputs(&socket);
    for (scale, widget) in [
        (1.0, "button"),
        (1.25, "toggle_button"),
        (1.5, "window_controls"),
        (2.0, "toggle_button"),
    ] {
        OutputManagerClient::apply(&socket, &outputs[0].name, OutputChange::Scale(scale));
        let is = shown(&compositor, scale, widget, "check");
        let want = shown(&compositor, scale, widget, "all");
        for (index, (is, want)) in is.iter().zip(&want).enumerate() {
            let other = is.bytes.iter().zip(&want.bytes).filter(|(a, b)| a != b);
            let other = other.count();
            assert_eq!(other, 0, "bytes of frame {index} of {widget} at {scale}");
        }
        let has_changed = is.windows(2).any(|two| two[0].bytes != two[1].bytes);
        assert!(
            has_changed,
            "the pointer changes nothing of {widget} at {scale}"
        );
    }
}
