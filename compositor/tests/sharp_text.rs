//! What the compositor draws itself, on outputs that show more pixels than the desktop has, in
//! those of a capture.
//!
//! Each test sets the environment of its whole process, and so is run in one of its own (as
//! nextest does).

use std::path::Path;
use std::time::{Duration, Instant};

use icedtea_compositor::decoration::{BUTTON_WIDTH, TITLE_BAR_HEIGHT};
use icedtea_compositor::lock::open_locker_socket;
use icedtea_compositor::pixels::{at_scale, step};
use icedtea_compositor::text::rasterize_title;
use icedtea_contract::Rectangle;
use icedtea_harness::{
    CapturedFrame, Compositor, InputMethodClient, OutputChange, OutputManagerClient,
    ScreencopyClient, SessionLockClient, TestClient, TextInputClient, VirtualKeyboardClient,
    VirtualPointerClient, runtime_dir,
};
use icedtea_icons::helper::{Helper, install};

const LEFT: u32 = 0x110;
const APP: &str = "square";
const TITLE: &str = "Hill, Mimi";
const GREEN: [u8; 3] = [0, 160, 0];
/// Those that Settings offers. At the first a window can be anywhere, which the next has to mend.
const SCALES: [f64; 5] = [2.0, 1.25, 1.5, 1.75, 1.0];

/// Have an app called [`APP`] with an icon that is a green square, and window symbols that are
/// squares as well.
fn install_icons(dir: &Path) {
    install(Helper::new(env!("CARGO_BIN_EXE_icedtea-compositor")));
    let theme = dir.join("icons/hicolor");
    let icons = theme.join("scalable/apps");
    std::fs::create_dir_all(&icons).expect("a theme");
    std::fs::write(
        theme.join("index.theme"),
        "[Icon Theme]\nName=hicolor\nDirectories=scalable/apps\n\n\
         [scalable/apps]\nSize=16\nMinSize=1\nMaxSize=512\nType=Scalable\n",
    )
    .expect("an index");
    let square = |colour: &str| {
        format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='16' height='16'>\
             <path fill='{colour}' d='M0 0H16V16H0Z'/></svg>"
        )
    };
    std::fs::write(icons.join("green.svg"), square("#00a000")).expect("written");
    for name in ["close", "maximize", "minimize", "restore"] {
        let file = icons.join(format!("window-{name}-symbolic.svg"));
        std::fs::write(file, square("#222222")).expect("written");
    }
    let apps = dir.join("applications");
    std::fs::create_dir_all(&apps).expect("a dir");
    let entry = "[Desktop Entry]\nName=App\nExec=app\nIcon=green\n";
    std::fs::write(apps.join(format!("{APP}.desktop")), entry).expect("an entry");
    // SAFETY: before anything here has started a thread.
    unsafe {
        std::env::set_var("HOME", dir);
        std::env::set_var("XDG_DATA_HOME", dir);
        std::env::set_var("XDG_DATA_DIRS", dir.join("none"));
        std::env::set_var("XDG_CONFIG_HOME", dir.join("none"));
    }
}

fn frame_of(compositor: &Compositor) -> Rectangle {
    let windows = compositor.snapshot().windows;
    let window = windows.iter().find(|w| w.app_id == APP);
    window.expect("the window").geometry
}

/// What is wrong with the title bar of the window at `at`, which is relative to the output that
/// `shot` is of.
fn flaw(shot: &CapturedFrame, at: Rectangle, scale: f64) -> Option<String> {
    let px = |length: i32| at_scale(length, scale);
    let (left, top) = (px(at.x), px(at.y));
    if (f64::from(left), f64::from(top)) != (f64::from(at.x) * scale, f64::from(at.y) * scale) {
        return Some(format!("it is between pixels: {at:?}"));
    }
    let (width, height) = (px(at.width - 3 * BUTTON_WIDTH), px(TITLE_BAR_HEIGHT));
    let pixel = |x: i32, y: i32| shot.rgb((left + x) as usize, (top + y) as usize);
    let band = pixel(1, 1);

    // The icon, and nothing of it beside.
    let (side, pad) = (px(16), px(8));
    let above = (height - side) / 2;
    for y in 0..height {
        for x in 0..2 * pad + side {
            let is_icon = (pad..pad + side).contains(&x) && (above..above + side).contains(&y);
            let wanted = if is_icon { GREEN } else { band };
            if pixel(x, y) != wanted {
                return Some(format!("{:?} at {:?} of the icon", pixel(x, y), (x, y)));
            }
        }
    }

    // The title, as it is when it is drawn for these pixels.
    let mut fonts = cosmic_text::FontSystem::new();
    let mut swash = cosmic_text::SwashCache::new();
    let white = [255; 4];
    let pad = 2 * pad + side;
    let title = rasterize_title(&mut fonts, &mut swash, TITLE, width, height, pad, white);
    let title = title.expect("there are fonts");
    let cover = |x: i32, y: i32| title[((y * width + x) * 4 + 3) as usize];
    let places = || (0..height).flat_map(|y| (pad..width).map(move |x| (x, y)));
    let full = places().find(|(x, y)| cover(*x, *y) == 255);
    let full = full.expect("a letter is thicker than a pixel");
    let colour = pixel(full.0, full.1);
    for (x, y) in places() {
        let share = f64::from(cover(x, y)) / 255.0;
        let is = pixel(x, y);
        for channel in 0..3 {
            let (from, to) = (f64::from(band[channel]), f64::from(colour[channel]));
            let wanted = from + (to - from) * share;
            if (f64::from(is[channel]) - wanted).abs() > 3.0 {
                return Some(format!("{is:?} at {:?} of the title", (x, y)));
            }
        }
    }

    // The symbols of the buttons: each has two colours, and so no edge is blurred.
    for button in 0..3 {
        let start = width + button * px(BUTTON_WIDTH);
        let row = |y: i32| (0..px(BUTTON_WIDTH)).map(move |x| pixel(start + x, y));
        let behind = pixel(start + 1, height / 2);
        let symbol = pixel(start + px(BUTTON_WIDTH) / 2, height / 2);
        let count = row(height / 2).filter(|is| *is == symbol).count();
        let others = row(height / 2).filter(|is| *is != symbol && *is != behind);
        if count != side as usize || others.count() != 0 {
            return Some(format!("button {button} has {count} pixels of its symbol"));
        }
    }
    None
}

fn wait_for(what: &str, mut is: impl FnMut() -> Option<String>) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while let Some(flaw) = is() {
        assert!(Instant::now() < deadline, "{what}: {flaw}");
        std::thread::sleep(Duration::from_millis(30));
    }
}

/// A pointer over a desktop of this size, in logical pixels.
struct Hand(VirtualPointerClient, (i32, i32));

impl Hand {
    fn go(&mut self, compositor: &Compositor, (x, y): (i32, i32)) {
        // The middle of the pixel: a hair less would be the one before.
        let middle = |at: i32| f64::from(2 * at + 1);
        let (width, height) = (2 * self.1.0 as u32, 2 * self.1.1 as u32);
        self.0.motion_absolute(middle(x), middle(y), width, height);
        self.settle(compositor);
    }

    fn button(&mut self, compositor: &Compositor, is_down: bool) {
        self.0.button(LEFT, is_down);
        self.settle(compositor);
    }

    fn settle(&mut self, compositor: &Compositor) {
        self.0.frame();
        self.0.pump();
        compositor.settle();
    }

    fn drag(&mut self, compositor: &Compositor, at: (i32, i32), by: (i32, i32)) {
        self.go(compositor, at);
        self.button(compositor, true);
        self.go(compositor, (at.0 + by.0, at.1 + by.1));
        self.button(compositor, false);
    }
}

/// The icon, the title and the buttons have all the pixels of the output, from where the window
/// opens to wherever it is dragged to, and each time that the scale changes.
// Mutation checks: draw any of the three for scale 1; leave out the size that it is shown at; do not
// move the window to whole pixels as the scale changes, as it is let go of, or as its left edge is.
#[test]
fn a_title_bar_is_drawn_for_the_pixels_of_its_output() {
    let dir = tempfile::tempdir().expect("tempdir");
    install_icons(dir.path());
    let compositor = Compositor::spawn();
    let output = OutputManagerClient::outputs(&compositor.socket)[0]
        .name
        .clone();
    let mut client = TestClient::map_decorated_toplevel(&compositor.socket, APP, TITLE);
    let mut screen = ScreencopyClient::spawn(&compositor.socket);
    for scale in SCALES {
        OutputManagerClient::apply(
            &compositor.socket,
            &output,
            OutputChange::ResizeScaled(1680, 1260, scale),
        );
        compositor.settle();
        let mut check = |what: &str| {
            wait_for(&format!("{what} at {scale}"), || {
                flaw(&screen.capture(), frame_of(&compositor), scale)
            });
        };
        check("after the change");
        let size = compositor.output_size();
        let mut hand = Hand(VirtualPointerClient::spawn(&compositor.socket), size);
        // Not by an edge of the screen, where it would be snapped.
        for to in [(63, 57), (58, 71), (49, 52)] {
            let at = frame_of(&compositor);
            let by = (to.0 - at.x, to.1 - at.y);
            hand.drag(&compositor, (at.x + 60, at.y + 10), by);
            let is = frame_of(&compositor);
            let off = (to.0 - is.x, to.1 - is.y);
            let near = 0..step(scale);
            assert!(near.contains(&off.0) && near.contains(&off.1), "{off:?}");
            check("after a drag");
        }
        let at = frame_of(&compositor);
        hand.drag(&compositor, (at.x - 1, at.y + at.height / 2), (-7, 0));
        client.redraw();
        compositor.settle();
        let is = frame_of(&compositor);
        assert_eq!(is.x + is.width, at.x + at.width, "the other edge stays");
        assert_ne!(is.x, at.x);
        check("after it was made wider");
    }
}

/// Windows that are snapped are on whole pixels too, also where the middle of the output is not.
// Mutation check: have the halves meet in the middle.
#[test]
fn a_window_that_is_snapped_is_on_whole_pixels() {
    let dir = tempfile::tempdir().expect("tempdir");
    install_icons(dir.path());
    let compositor = Compositor::spawn();
    let output = OutputManagerClient::outputs(&compositor.socket)[0]
        .name
        .clone();
    let _client = TestClient::map_decorated_toplevel(&compositor.socket, APP, TITLE);
    let mut screen = ScreencopyClient::spawn(&compositor.socket);
    // It is 1030 x 766 then, and half of that no whole pixels.
    let change = OutputChange::ResizeScaled(1288, 958, 1.25);
    OutputManagerClient::apply(&compositor.socket, &output, change);
    compositor.settle();
    let (width, height) = compositor.output_size();
    let mut hand = Hand(
        VirtualPointerClient::spawn(&compositor.socket),
        (width, height),
    );
    for to in [
        (width - 1, height / 2),
        (width / 2, height - 1),
        (width - 1, height - 1),
        (0, height - 1),
    ] {
        let at = frame_of(&compositor);
        let from = (at.x + 60, at.y + 10);
        hand.drag(&compositor, from, (to.0 - from.0, to.1 - from.1));
        let is = frame_of(&compositor);
        assert!(is.width > width / 3 && is.height > height / 3, "{is:?}");
        let is_beyond = is.x > width / 2 || is.y > height / 2;
        assert!(is_beyond, "it is snapped: {is:?}");
        wait_for(&format!("dragged to {to:?}"), || {
            flaw(&screen.capture(), frame_of(&compositor), 1.25)
        });
    }
}

/// So are windows that go to an edge of the screen, with any gap there and below any panel, and
/// they stay so when the output gets as many more pixels as it is scaled by. One that is fullscreen
/// has all of the screen.
// Mutation checks: have a window that is maximized, or the outer edge of one that is snapped, right
// after the gap; leave out the scale of what the windows were last placed by.
#[test]
fn a_window_at_the_edge_of_the_screen_is_on_whole_pixels() {
    let dir = tempfile::tempdir().expect("tempdir");
    install_icons(dir.path());
    for (gap, panel) in [(5, 0), (8, 30)] {
        let mut config = icedtea_registry_schema::default_config();
        config.appearance.snap_gap = gap;
        let compositor = Compositor::spawn_configured(config);
        let output = OutputManagerClient::outputs(&compositor.socket)[0]
            .name
            .clone();
        let _panel = (panel > 0).then(|| TestClient::map_layer_panel(&compositor.socket, panel));
        let mut client = TestClient::map_decorated_toplevel(&compositor.socket, APP, TITLE);
        let mut screen = ScreencopyClient::spawn(&compositor.socket);
        // It is as large as ever for its windows.
        let (width, height) = (1280, 960);
        let mut on_each_scale = |what: &str, at_one: Option<Rectangle>| {
            for scale in [1.25, 1.5, 1.0, 1.75, 1.0] {
                let px = |side| at_scale(side, scale);
                let change = OutputChange::ResizeScaled(px(width), px(height), scale);
                OutputManagerClient::apply(&compositor.socket, &output, change);
                compositor.settle();
                let what = format!("{what}, with {gap} and {panel}, at {scale}");
                wait_for(&what, || {
                    let is = screen.capture().width == px(width) as u32;
                    (!is).then(|| "it has another size".to_string())
                });
                wait_for(&what, || {
                    flaw(&screen.capture(), frame_of(&compositor), scale)
                });
                let is = frame_of(&compositor);
                let Some(one) = at_one else {
                    continue;
                };
                let near = 0..step(scale);
                // The inner edge of a half goes to the left.
                let by = if one.x > width / 2 {
                    one.x - is.x
                } else {
                    is.x - one.x
                };
                assert!(near.contains(&by), "{what}: {is:?}");
                assert!(near.contains(&(is.y - one.y)), "{what}: {is:?}");
                let ends = |at: Rectangle| (at.x + at.width, at.y + at.height);
                if one.x < width / 2 && one.width < width / 2 {
                    assert!(near.contains(&(ends(one).0 - ends(is).0)), "{what}");
                } else {
                    assert_eq!(ends(is).0, ends(one).0, "{what}");
                }
                assert_eq!(ends(is).1, ends(one).1, "{what}");
            }
        };
        let change = OutputChange::ResizeScaled(width, height, 1.0);
        OutputManagerClient::apply(&compositor.socket, &output, change);
        compositor.settle();
        let mut hand = Hand(
            VirtualPointerClient::spawn(&compositor.socket),
            (width, height),
        );
        let at = frame_of(&compositor);
        let by = (143 - at.x, 157 - at.y);
        hand.drag(&compositor, (at.x + 60, at.y + 10), by);
        assert_eq!(frame_of(&compositor).x, 143);
        on_each_scale("anywhere", None);
        let free = height - panel;
        for (to, one) in [
            (
                (0, height / 2),
                Rectangle {
                    x: gap,
                    y: panel + gap,
                    width: width / 2 - 2 * gap,
                    height: free - 2 * gap,
                },
            ),
            (
                (width - 1, height / 2),
                Rectangle {
                    x: width / 2 + gap,
                    y: panel + gap,
                    width: width / 2 - 2 * gap,
                    height: free - 2 * gap,
                },
            ),
        ] {
            let at = frame_of(&compositor);
            let from = (at.x + 60, at.y + 10);
            hand.drag(&compositor, from, (to.0 - from.0, to.1 - from.1));
            assert_eq!(frame_of(&compositor), one, "it is snapped");
            on_each_scale("snapped", Some(one));
        }
        client.request_maximize(true);
        compositor.settle();
        let all = Rectangle {
            x: gap,
            y: panel + gap,
            width: width - 2 * gap,
            height: free - 2 * gap,
        };
        wait_for("maximized", || {
            let is = frame_of(&compositor);
            (is != all).then(|| format!("{is:?}"))
        });
        on_each_scale("maximized", Some(all));

        // It opens as it is going to be, too.
        client.request_fullscreen(true);
        compositor.settle();
        for scale in [1.25, 1.5, 1.75] {
            let (across, down) = (at_scale(width, scale), at_scale(height, scale));
            let change = OutputChange::ResizeScaled(across, down, scale);
            OutputManagerClient::apply(&compositor.socket, &output, change);
            compositor.settle();
            client.redraw();
            compositor.settle();
            let is = frame_of(&compositor);
            assert_eq!((is.x, is.y, is.width, is.height), (0, 0, width, height));
            wait_for(&format!("fullscreen at {scale}"), || {
                let shot = screen.capture();
                let (right, bottom) = (across as usize - 1, down as usize - 1);
                let corners = [(0, 0), (right, 0), (0, bottom), (right, bottom)];
                let of = corners.map(|(x, y)| shot.rgb(x, y));
                let middle = shot.rgb(right / 2, bottom / 2);
                (of != [middle; 4]).then(|| format!("{of:?} around {middle:?}"))
            });
        }
    }
}

/// A window is drawn for the output that has the most of it, and anew as that is another.
// Mutation checks: go by the first output, or by the largest scale.
#[test]
fn a_title_bar_is_drawn_for_the_output_that_it_is_dragged_to() {
    let dir = tempfile::tempdir().expect("tempdir");
    install_icons(dir.path());
    icedtea_harness::OUTPUTS.store(2, std::sync::atomic::Ordering::Relaxed);
    let compositor = Compositor::spawn();
    let outputs = OutputManagerClient::outputs(&compositor.socket);
    let scales = [1.25, 2.0];
    // The one on the left comes to be narrower than it was.
    let mut outputs = outputs;
    outputs.sort_by_key(|output| output.position);
    for (output, scale) in outputs.iter().zip(scales) {
        let change = OutputChange::ResizeScaled(1600, 1200, scale);
        OutputManagerClient::apply(&compositor.socket, &output.name, change);
        compositor.settle();
    }
    let change = OutputChange::Move(1280, 0);
    OutputManagerClient::apply(&compositor.socket, &outputs[1].name, change);
    compositor.settle();
    let _client = TestClient::map_decorated_toplevel(&compositor.socket, APP, TITLE);
    compositor.settle();
    let mut screen = ScreencopyClient::spawn(&compositor.socket);
    let mut hand = Hand(
        VirtualPointerClient::spawn(&compositor.socket),
        (1280 + 800, 960),
    );
    let left_of = |on: usize| if on == 0 { 0 } else { 1280 };
    for (on, x) in [(1, 1307), (0, 51), (1, 1293)] {
        let at = frame_of(&compositor);
        hand.drag(&compositor, (at.x + 60, at.y + 10), (x - at.x, 41 - at.y));
        wait_for(&format!("on output {on}"), || {
            let at = frame_of(&compositor);
            let at = Rectangle {
                x: at.x - left_of(on),
                ..at
            };
            let shots = screen.capture_all();
            assert_eq!(shots.len(), 2);
            // They are told of in the order in which they came.
            let flaws: Vec<_> = shots
                .iter()
                .map(|shot| flaw(shot, at, scales[on]))
                .collect();
            if flaws.contains(&None) {
                None
            } else {
                Some(format!("{flaws:?}"))
            }
        });
    }
}

/// Whether `shot` has `text` as it is drawn for so many pixels. `is` says which colour one has
/// that is covered by so much, if that is known.
fn has_text(
    shot: &CapturedFrame,
    text: &str,
    (left, top): (i32, i32),
    (width, height): (i32, i32),
    pad: i32,
    is: impl Fn(i32, u8) -> Option<[u8; 3]>,
) -> Result<(), String> {
    let mut fonts = cosmic_text::FontSystem::new();
    let mut swash = cosmic_text::SwashCache::new();
    let drawn = rasterize_title(&mut fonts, &mut swash, text, width, height, pad, [255; 4]);
    let drawn = drawn.expect("there are fonts");
    for y in 0..height {
        for x in 0..width {
            let Some(wanted) = is(x, drawn[((y * width + x) * 4 + 3) as usize]) else {
                continue;
            };
            let pixel = shot.rgb((left + x) as usize, (top + y) as usize);
            let is_near = |(a, b): (&u8, &u8)| a.abs_diff(*b) <= 3;
            if !pixel.iter().zip(&wanted).all(is_near) {
                return Err(format!("{pixel:?} for {wanted:?} at {:?}", (x, y)));
            }
        }
    }
    Ok(())
}

fn width_of(text: &str) -> i32 {
    let mut fonts = cosmic_text::FontSystem::new();
    icedtea_compositor::ime_overlay::measure_preedit(&mut fonts, text, 0).width
}

/// What is said over a locked session is drawn for each scale that its output gets.
// Mutation checks: draw it for scale 1; keep it as the scale changes; put it between pixels.
#[test]
fn the_notice_over_a_locked_session_is_drawn_for_its_output() {
    const NOTICE: &str = "This session is locked. Press Esc to go back to the lock screen.";
    const LINES: i32 = 4;
    const CTRL_ALT_DELETE: [u32; 3] = [29, 56, 111];
    let compositor = Compositor::spawn();
    let output = OutputManagerClient::outputs(&compositor.socket)[0]
        .name
        .clone();
    let mut locker = SessionLockClient::spawn(&compositor.socket);
    locker.lock();
    assert!(locker.wait_locked(), "never locked");
    // It stands in for the user's own keyboard.
    let socket = open_locker_socket(&runtime_dir().join(&compositor.socket));
    let socket = socket.expect("the socket for lockers");
    let path = socket.path().to_str().expect("text");
    let mut keyboard = VirtualKeyboardClient::spawn(path);
    for key in CTRL_ALT_DELETE {
        keyboard.key_down(key);
    }
    keyboard.pump();
    let mut screen = ScreencopyClient::spawn(&compositor.socket);
    let wide = width_of(NOTICE) + 2;
    for scale in SCALES {
        OutputManagerClient::apply(&compositor.socket, &output, OutputChange::Scale(scale));
        compositor.settle();
        let (width, height) = compositor.output_size();
        let start = |at: i32| at_scale(at - at.rem_euclid(step(scale)), scale);
        let place = (
            start((width - wide) / 2),
            start((height - LINES * TITLE_BAR_HEIGHT) / 2),
        );
        let size = (at_scale(wide, scale), at_scale(TITLE_BAR_HEIGHT, scale));
        wait_for(&format!("the notice at {scale}"), || {
            let shot = screen.capture();
            has_text(&shot, NOTICE, place, size, 0, |_, cover| {
                Some([(u32::from(cover) * 0xe0 / 255) as u8; 3])
            })
            .err()
        });
    }
}

/// So is what an input method has yet to write, at the caret of a program.
// Mutation checks: draw it for scale 1; leave out the size that it is shown at, for one that is new
// or for one that there was; put it between pixels.
#[test]
fn text_that_is_being_composed_is_drawn_for_its_output() {
    const TEXTS: [&str; 2] = ["ni", "nihon"];
    let compositor = Compositor::spawn();
    let output = OutputManagerClient::outputs(&compositor.socket)[0]
        .name
        .clone();
    OutputManagerClient::apply(&compositor.socket, &output, OutputChange::Scale(1.25));
    let _keyboard = VirtualKeyboardClient::spawn(&compositor.socket);
    let mut method = InputMethodClient::spawn(&compositor.socket);
    let mut field = TextInputClient::spawn(&compositor.socket);
    assert!(field.wait_until(|c| c.entered() >= 1), "never focused");
    field.enable();
    field.commit_with("q", 1, 1, (101, 203, 2, 16));
    assert!(method.wait_until(|s| s.activates() >= 1), "never activated");
    let mut screen = ScreencopyClient::spawn(&compositor.socket);
    for text in TEXTS {
        method.send_commit(Some(text), None, None);
        wait_for(text, || {
            method.pump();
            field.pump();
            let Some((x, y)) = compositor.preedit_overlay() else {
                return Some("it is not there".to_owned());
            };
            if x % 4 != 0 || y % 4 != 0 {
                return Some(format!("it is between pixels: {:?}", (x, y)));
            }
            let place = (at_scale(x, 1.25), at_scale(y, 1.25));
            let caret = at_scale(8 + width_of(text), 1.25);
            let size = (at_scale(16 + width_of(text), 1.25), 35);
            let shot = screen.capture();
            let behind = shot.rgb((place.0 + 1) as usize, (place.1 + 1) as usize);
            has_text(&shot, text, place, size, 10, |x, cover| {
                // The edge of a letter has the program behind it, which is not known here.
                match cover {
                    _ if x >= caret => None,
                    0 => Some(behind),
                    255 => Some([255; 3]),
                    _ => None,
                }
            })
            .err()
        });
    }
}
