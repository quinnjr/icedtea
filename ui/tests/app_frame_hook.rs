//! P5's `App::on_frame` (contract §6 P5-D5): the per-frame window hook M5's
//! apps write their probe report from.
//!
//! Harness-driven because the hook's whole point is a *live* `Window`: the
//! app runs on its own thread against `icedtea_harness::Compositor`, and the
//! test thread watches a counter and a probe label the hook publishes.

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_harness::Compositor;
use icedtea_ui::css::cascade::CompiledSheet;
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::builders::{box_, button};
use icedtea_ui::view::{App, Cmd, Inbox, View};
use icedtea_ui::widgets::Orientation;
use icedtea_ui::window::{Role, SurfaceSpec, Window};

#[derive(Clone, Debug, PartialEq)]
#[allow(
    dead_code,
    reason = "never constructed; only names the App's message type"
)]
enum Msg {
    Never,
}

/// An app that is told to quit before its first frame has none, and does the rest of what it was
/// told with that.
// Mutation checks: paint once more; leave out the commands that come after the one to quit.
#[test]
fn an_app_that_quits_before_its_first_frame_shows_none() {
    let compositor = Compositor::spawn();
    let spec = SurfaceSpec {
        role: Role::Toplevel,
        size: (200, 60),
        title: "quits".to_string(),
        app_id: "org.icedtea.Quits".to_string(),
    };
    let sheet = CompiledSheet::compile("window { background-color: #ffffff; }");
    let path = compositor.socket_path();
    let window = Window::open_at_path(path, spec, sheet, FontDatabase::new()).expect("a window");
    let (inbox, tx) = Inbox::new().expect("an inbox");
    let (order, done) = std::sync::mpsc::channel();
    for n in 0..2 {
        tx.send(n).expect("it is there");
    }
    let is_done = order.clone();
    App::new(
        (),
        move |_m: &mut (), n: i32| {
            let order = order.clone();
            let task = Cmd::Task(std::rc::Rc::new(move || order.send(n).expect("sent")));
            Cmd::Batch(vec![Cmd::Quit, task])
        },
        |_m: &()| -> View<i32> { box_(Orientation::Horizontal, []) },
    )
    .with_inbox(inbox)
    .on_frame(move |_| is_done.send(-1).expect("sent"))
    .run(window)
    .expect("it ends");
    assert_eq!(done.iter().collect::<Vec<_>>(), [0, 1]);
}

#[test]
fn on_frame_sees_the_live_windows_probe_points() {
    let compositor = Compositor::spawn();
    // The full socket path, connected by name so this test never mutates the
    // process-global `WAYLAND_DISPLAY` beside its neighbours — `Window::open_at_path`
    // is exactly `ui/tests/ingress.rs`'s way out of that shared environment.
    let socket_path = compositor.socket_path().to_path_buf();

    let frames = Arc::new(AtomicUsize::new(0));
    let labels: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let frames_in = frames.clone();
    let labels_in = labels.clone();

    std::thread::spawn(move || {
        let spec = SurfaceSpec {
            role: Role::Toplevel,
            size: (200, 60),
            title: "on-frame".to_string(),
            app_id: "org.icedtea.OnFrame".to_string(),
        };
        let sheet = CompiledSheet::compile(
            "window { background-color: #ffffff; } \
             button { min-width: 40px; min-height: 20px; background-color: #808080; }",
        );
        let Ok(window) = Window::open_at_path(&socket_path, spec, sheet, FontDatabase::new())
        else {
            return;
        };
        let _ = App::new(
            (),
            |_m: &mut (), _msg: Msg| Cmd::None,
            |_m: &()| -> View<Msg> {
                box_(
                    Orientation::Horizontal,
                    [button::<Msg>("hello").id("greeting")],
                )
            },
        )
        .on_frame(move |w| {
            frames_in.fetch_add(1, Ordering::SeqCst);
            let mut seen = labels_in.lock().expect("labels");
            for point in w.probe_points() {
                if !seen.contains(&point.label) {
                    seen.push(point.label);
                }
            }
        })
        .run(window);
    });

    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if frames.load(Ordering::SeqCst) > 0 && !labels.lock().expect("labels").is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    assert!(
        frames.load(Ordering::SeqCst) > 0,
        "on_frame never ran against a live window"
    );
    let seen = labels.lock().expect("labels").clone();
    assert!(
        seen.iter().any(|l| l == "greeting"),
        "the hook must see the live window's probe points; saw {seen:?}"
    );
}
