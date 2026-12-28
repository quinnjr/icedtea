//! On an output with more pixels than its surfaces have, the compositor shows what a client has
//! drawn pixel by pixel, and nothing enlarged: a window, a menu and a tooltip of it.

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use icedtea_harness::{
    CapturedFrame, Compositor, OutputChange, OutputManagerClient, ScreencopyClient,
    VirtualPointerClient,
};
use icedtea_ui::css::cascade::CompiledSheet;
use icedtea_ui::layout::{Align, Rect};
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::builders::{box_, label};
use icedtea_ui::view::{App, Cmd, View};
use icedtea_ui::wayland::BTN_LEFT;
use icedtea_ui::widgets::Orientation;
use icedtea_ui::widgets::button::button_from;
use icedtea_ui::window::popup::{PopupAnchorPoint, Positioner};
use icedtea_ui::window::{LayerSpec, Role, SurfaceSpec, Window};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

/// The size of a window that is whole pixels at each of the scales.
const WHOLE: (u32, u32) = (304, 44);
const TOP: zwlr_layer_surface_v1::Anchor =
    zwlr_layer_surface_v1::Anchor::Top.union(zwlr_layer_surface_v1::Anchor::Left);
const SCALES: [f64; 4] = [1.25, 1.5, 1.75, 2.0];

type Rgb = [u8; 3];
/// The colours of the window, of its menu, and of its tooltip: a line and what is between two.
const WINDOW: [Rgb; 2] = [[0, 0, 0], [255, 255, 0]];
const MENU: [Rgb; 2] = [[255, 0, 0], [0, 255, 255]];
const TIP: [Rgb; 2] = [[0, 0, 255], [0, 255, 0]];

/// Rows of lines that are 1 px wide, with odd numbers between them.
fn sheet() -> CompiledSheet {
    CompiledSheet::compile(
        ".bars { min-width: 5px; border-left: 1px solid; }
         window .bars { background-color: #ff0; border-color: #000; }
         popup .bars { background-color: #0ff; border-color: #f00; }
         tooltip { background-color: #0f0; border: 1px solid #00f; color: #0f0; padding: 5px; }
         label { min-width: 5px; }
         button { min-width: 0; min-height: 0; padding: 0; margin: 0; border: none; }",
    )
}

fn bars<Msg: Clone + 'static>() -> View<Msg> {
    let bars = (0..60).map(|_| label("").class("bars").tooltip("a tip").valign(Align::Fill));
    box_(Orientation::Horizontal, bars)
}

/// An app with a window in the corner that `anchor` says, which opens a menu at a click. Gives how many frames it has
/// drawn.
fn open(
    compositor: &Compositor,
    anchor: zwlr_layer_surface_v1::Anchor,
    size: (u32, u32),
) -> Arc<AtomicU64> {
    let socket = compositor.socket_path().to_path_buf();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let spec = SurfaceSpec {
            role: Role::Layer(LayerSpec {
                layer: zwlr_layer_shell_v1::Layer::Top,
                anchor,
                margin: [0; 4],
                exclusive_zone: 0,
                keyboard: zwlr_layer_surface_v1::KeyboardInteractivity::None,
            }),
            size,
            title: "sharp".to_owned(),
            app_id: "org.icedtea.Sharp".to_owned(),
        };
        let window = Window::open_at_path(&socket, spec, sheet(), FontDatabase::new());
        let window = window.expect("a window");
        tx.send(window.commits()).expect("the test");
        let _ = App::new(
            (),
            |(), ()| {
                // Neither its place nor its size is whole pixels at any of the scales.
                let at = Rect::new(13.0, 11.0, 10.0, 40.0);
                Cmd::OpenPopup {
                    anchor: PopupAnchorPoint::Rect(at),
                    positioner: Positioner::menu(at, (97, 53)),
                    view: Rc::new(bars),
                }
            },
            |()| button_from(bars()).on_click(()),
        )
        .with_sheet(sheet())
        .run(window);
    });
    rx.recv().expect("the app's thread")
}

/// Where the first and the last pixel of `colour` is, each way.
fn bounds(frame: &CapturedFrame, colour: Rgb) -> Option<[usize; 4]> {
    let mut found: Option<[usize; 4]> = None;
    for y in 0..frame.height as usize {
        for x in 0..frame.width as usize {
            if frame.rgb(x, y) == colour {
                let [left, top, right, bottom] = found.unwrap_or([x, y, x, y]);
                found = Some([left.min(x), top.min(y), right.max(x), bottom.max(y)]);
            }
        }
    }
    found
}

/// What is wrong with the surface of these colours: one that is neither, or a line that is not as
/// thick as the others.
fn flaw(frame: &CapturedFrame, colours: [Rgb; 2], thick: usize) -> Option<String> {
    let Some([left, top, right, bottom]) = bounds(frame, colours[1]) else {
        return Some("it is not there".to_owned());
    };
    for y in top..=bottom {
        let row: Vec<Rgb> = (left..=right).map(|x| frame.rgb(x, y)).collect();
        if let Some(x) = row.iter().position(|pixel| !colours.contains(pixel)) {
            return Some(format!("{:?} at {:?}", row[x], (left + x, y)));
        }
        let lines = row.chunk_by(|a, b| a == b);
        let mut lines = lines.filter(|run| run[0] == colours[0]);
        if let Some(line) = lines.find(|line| line.len() != thick) {
            return Some(format!("a line of {} at {y}", line.len()));
        }
    }
    None
}

fn wait_for(what: &str, mut is: impl FnMut() -> Option<String>) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while let Some(flaw) = is() {
        assert!(Instant::now() < deadline, "{what}: {flaw}");
        std::thread::sleep(Duration::from_millis(30));
    }
}

/// The scale of the output changes while a window is shown, and it is drawn once for that.
// Mutation checks: do not bind the viewporter; have `Scales::listen` ask for no fraction; give a
// popup the size that was asked for.
#[test]
fn a_surface_is_drawn_for_each_scale_its_output_gets() {
    let compositor = Compositor::spawn();
    let output = OutputManagerClient::outputs(&compositor.socket)[0]
        .name
        .clone();
    let frames = open(&compositor, TOP, WHOLE);
    let mut screen = ScreencopyClient::spawn(&compositor.socket);
    wait_for("at 1", || flaw(&screen.capture(), WINDOW, 1));
    for scale in SCALES {
        compositor.settle();
        std::thread::sleep(Duration::from_millis(200));
        let before = frames.load(Ordering::Relaxed);
        OutputManagerClient::apply(&compositor.socket, &output, OutputChange::Scale(scale));
        let what = format!("the window at {scale}");
        wait_for(&what, || flaw(&screen.capture(), WINDOW, scale as usize));
        std::thread::sleep(Duration::from_millis(200));
        let drawn = frames.load(Ordering::Relaxed) - before;
        assert_eq!(drawn, 1, "frames for the change to {scale}");
    }
}

/// What opens on such an output is drawn for it from the first frame.
// Mutation checks: guess 1 for a new window; have a popup start at 1.
#[test]
fn a_new_surface_is_drawn_for_its_output_at_once() {
    for scale in SCALES {
        let compositor = Compositor::spawn();
        let output = OutputManagerClient::outputs(&compositor.socket)[0]
            .name
            .clone();
        OutputManagerClient::apply(&compositor.socket, &output, OutputChange::Scale(scale));
        let frames = open(&compositor, TOP, WHOLE);
        let commits = || {
            compositor.settle();
            std::thread::sleep(Duration::from_millis(300));
            frames.load(Ordering::Relaxed)
        };
        let mut screen = ScreencopyClient::spawn(&compositor.socket);
        let thick = scale as usize;
        wait_for(&format!("the window at {scale}"), || {
            flaw(&screen.capture(), WINDOW, thick)
        });
        assert_eq!(commits(), 1, "frames of the window at {scale}");

        // The tooltip, and then a menu in its place.
        let mut pointer = VirtualPointerClient::spawn(&compositor.socket);
        let frame = screen.capture();
        let to = |pointer: &mut VirtualPointerClient, x: f64, y: f64| {
            let size = (
                f64::from(frame.width) / scale,
                f64::from(frame.height) / scale,
            );
            pointer.motion_absolute(x, y, size.0 as u32, size.1 as u32);
            pointer.frame();
            pointer.pump();
        };
        wait_for(&format!("the tooltip at {scale}"), || {
            to(&mut pointer, 57.0, 20.0);
            flaw(&screen.capture(), [TIP[1]; 2], 0).filter(|flaw| flaw.contains("not there"))
        });
        let frame = screen.capture();
        let [left, top, right, bottom] = bounds(&frame, TIP[0]).expect("the tooltip has an edge");
        for x in left..=right {
            for y in top..=bottom {
                let is = frame.rgb(x, y);
                assert!(TIP.contains(&is), "{is:?} at {:?} at {scale}", (x, y));
            }
        }
        pointer.button(BTN_LEFT, true);
        pointer.frame();
        pointer.button(BTN_LEFT, false);
        pointer.frame();
        pointer.pump();
        wait_for(&format!("the menu at {scale}"), || {
            flaw(&screen.capture(), MENU, thick)
        });
    }
}

/// A surface that does not begin where a pixel does, for the output is not a whole number of them,
/// and a menu that stays open as the scale changes.
// Mutation checks: ask for the size as it is, for the window as it opens, or as the scale changes;
// or for the menu then.
#[test]
fn what_is_between_pixels_is_sharp_all_the_same() {
    // What is whole at the one still is at the others, but not what is at scale 1.
    for first in [1.25, 1.0] {
        between_pixels(first);
    }
}

fn between_pixels(first: f64) {
    let compositor = Compositor::spawn();
    let output = OutputManagerClient::outputs(&compositor.socket)[0]
        .name
        .clone();
    let scale = |scale: f64| {
        let change = OutputChange::ResizeScaled(1283, 723, scale);
        OutputManagerClient::apply(&compositor.socket, &output, change);
        compositor.settle();
    };
    scale(first);
    let _frames = open(
        &compositor,
        zwlr_layer_surface_v1::Anchor::Bottom | zwlr_layer_surface_v1::Anchor::Right,
        (301, 41),
    );
    let mut screen = ScreencopyClient::spawn(&compositor.socket);
    wait_for(&format!("the window at {first}"), || {
        flaw(&screen.capture(), WINDOW, 1)
    });
    let [left, _, _, bottom] = bounds(&screen.capture(), WINDOW[1]).expect("it is there");
    let mut pointer = VirtualPointerClient::spawn(&compositor.socket);
    pointer.motion_absolute(left as f64 + 20.0, bottom as f64 - 5.0, 1283, 723);
    pointer.frame();
    pointer.pump();
    compositor.settle();
    for is_down in [true, false] {
        pointer.button(BTN_LEFT, is_down);
        pointer.frame();
    }
    pointer.pump();
    wait_for(&format!("the menu at {first}"), || {
        flaw(&screen.capture(), MENU, 1)
    });
    for new in [1.25, 1.5, 2.0, 1.75] {
        scale(new);
        for (name, colours) in [("window", WINDOW), ("menu", MENU)] {
            wait_for(&format!("the {name} at {new}"), || {
                flaw(&screen.capture(), colours, new as usize)
            });
        }
    }
}
