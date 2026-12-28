//! A window with nothing new to show leaves the screen, and the CPU, alone.
//!
//! Every paint asks for a frame callback, and every callback wakes the loop: a
//! loop that paints whenever it wakes never sleeps again. Counted in commits
//! against a live compositor, since only there does the callback come back.

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use icedtea_harness::{
    Compositor, OutputChange, OutputManagerClient, ScreencopyClient, VirtualKeyboardClient,
};
use icedtea_ui::css::cascade::CompiledSheet;
use icedtea_ui::layout::Rect;
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::builders::{PanedExt as _, box_, button, paned};
use icedtea_ui::view::inbox::{Inbox, InboxSender};
use icedtea_ui::view::{App, Cmd, PopupEvent, View};
use icedtea_ui::widgets::Orientation;
use icedtea_ui::window::popup::{PopupAnchorPoint, PopupKey, Positioner};
use icedtea_ui::window::{Role, SurfaceSpec, Window};

#[derive(Clone, Debug, PartialEq)]
enum Msg {
    /// Show the other class, which the sheet has a transition to.
    Toggle,
    Open,
    Opened(PopupKey),
    Nothing,
}

const SHEET: &str = "\
@keyframes spin { from { opacity: 0.2; } to { opacity: 1; } }
window { background-color: #ffffff; }
button { min-width: 60px; min-height: 24px; background-color: #808080; }
.fading { transition: background-color 200ms linear; }
.fading.on { background-color: #ff0000; }
.late { transition: background-color 0s 300ms; }
.late.on { background-color: #ff0000; }
separator { min-width: 1px; min-height: 20px; background-color: #0000ff; }
.spinning { animation: spin 300ms linear infinite; }
";

struct Running {
    compositor: Compositor,
    commits: Arc<AtomicU64>,
    tx: InboxSender<Msg>,
}

impl Running {
    fn start(class: &'static str) -> Running {
        let compositor = Compositor::spawn();
        let socket = compositor.socket_path().to_path_buf();
        let (hello, ready) = mpsc::channel();
        std::thread::spawn(move || {
            let spec = SurfaceSpec {
                role: Role::Toplevel,
                size: (200, 60),
                title: "idle".to_owned(),
                app_id: "org.icedtea.Idle".to_owned(),
            };
            let sheet = CompiledSheet::compile(SHEET);
            let window = Window::open_at_path(&socket, spec, sheet, FontDatabase::new())
                .expect("the window opens");
            let (inbox, tx) = Inbox::<Msg>::new().expect("inbox");
            hello.send((window.commits(), tx)).expect("the test waits");
            let _ = App::new(
                false,
                move |on: &mut bool, msg: Msg| match msg {
                    Msg::Toggle => {
                        *on = !*on;
                        Cmd::None
                    }
                    Msg::Open => {
                        let anchor = Rect::new(0.0, 0.0, 10.0, 10.0);
                        Cmd::OpenPopup {
                            anchor: PopupAnchorPoint::Rect(anchor),
                            positioner: Positioner::menu(anchor, (120, 80)),
                            view: Rc::new(|| button("in a popup")),
                        }
                    }
                    Msg::Opened(key) if class == "sizeless" => Cmd::ResizePopup(key, (0, 0)),
                    Msg::Opened(_) | Msg::Nothing => Cmd::None,
                },
                move |on: &bool| -> View<Msg> {
                    if class == "paned" {
                        let side = || box_(Orientation::Horizontal, Vec::new());
                        return paned(Orientation::Horizontal, side(), side())
                            .position(60)
                            .width_request(200)
                            .height_request(40);
                    }
                    let mut classes = vec![class];
                    let is_counting = class == "counting";
                    if *on && !is_counting {
                        classes.push("on");
                    }
                    let text = match (is_counting, *on) {
                        (false, _) => "hello",
                        (true, false) => "0",
                        (true, true) => "1",
                    };
                    box_(
                        Orientation::Horizontal,
                        [button::<Msg>(text).classes(&classes)],
                    )
                },
            )
            .with_inbox(inbox)
            .with_autofocus_first(class == "paned")
            .on_popup(|ev| match ev {
                PopupEvent::Opened(key) => Some(Msg::Opened(key)),
                _ => None,
            })
            .run(window);
        });
        let (commits, tx) = ready
            .recv_timeout(Duration::from_secs(20))
            .expect("the window never opened");
        Running {
            compositor,
            commits,
            tx,
        }
    }

    fn commits(&self) -> u64 {
        self.commits.load(Ordering::Relaxed)
    }

    /// [`Running::settled`], once something was committed after `before`: until
    /// then the app may just not have got round to its message.
    fn settled_past(&self, before: u64) -> u64 {
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.commits() == before {
            assert!(Instant::now() < deadline, "nothing was committed");
            std::thread::sleep(Duration::from_millis(20));
        }
        self.settled()
    }

    /// Wait until nothing was committed for half a second, and return how much
    /// was by then.
    fn settled(&self) -> u64 {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let before = self.commits();
            std::thread::sleep(Duration::from_millis(500));
            if before > 0 && self.commits() == before {
                return before;
            }
            assert!(
                Instant::now() < deadline,
                "still committing: {before} so far"
            );
        }
    }
}

#[test]
fn a_window_nothing_happens_to_stops_committing() {
    let app = Running::start("plain");
    let commits = app.settled();
    assert!(commits < 20, "{commits} commits to show one button");
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(app.commits(), commits, "an idle window committed again");
}

#[test]
fn a_transition_is_painted_to_its_end_and_no_further() {
    let app = Running::start("fading");
    let before = app.settled();
    app.tx.send(Msg::Toggle).expect("the app is running");
    let after = app.settled_past(before);
    assert!(
        after >= before + 4,
        "{} commits for a 200 ms transition",
        after - before
    );
}

/// It is over the moment its delay is, so no frame ever finds it running.
#[test]
fn a_transition_of_no_length_shows_its_end_after_its_delay() {
    let app = Running::start("late");
    let mut seen = app.settled();
    // The delay runs from when the message was handled, so nothing committed
    // this late is what it did at once. Without the end there is nothing.
    // It may be handled before this thread runs again: the time is taken first.
    let sent = Instant::now();
    app.tx.send(Msg::Toggle).expect("the app is running");
    let mut last = Duration::ZERO;
    while last < Duration::from_millis(300) {
        assert!(
            sent.elapsed() < Duration::from_secs(20),
            "nothing was committed after the delay, only {last:?} into it"
        );
        std::thread::sleep(Duration::from_millis(5));
        if app.commits() != seen {
            seen = app.commits();
            last = sent.elapsed();
        }
    }
    app.settled();
}

#[test]
fn an_endless_animation_keeps_the_window_going_at_the_frame_rate() {
    let app = Running::start("spinning");
    let start = Instant::now();
    while app.commits() < 30 {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "the animation stalled after {} commits",
            app.commits()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let before = app.commits();
    std::thread::sleep(Duration::from_secs(1));
    let rate = app.commits() - before;
    assert!((10..=130).contains(&rate), "{rate} commits in a second");
}

/// What happens in the window is no reason to paint its popup, and what changes nothing on
/// either is no reason to paint at all.
// Mutation check: paint every surface with each frame; paint again after each frame; go by the
// nodes alone, which do not know the text.
#[test]
fn only_the_surface_that_changed_is_painted() {
    let app = Running::start("counting");
    let mut commits = app.settled();
    for in_popup in [false, true] {
        if in_popup {
            app.tx.send(Msg::Open).expect("the app is running");
            commits = app.settled_past(commits);
        }
        app.tx.send(Msg::Toggle).expect("the app is running");
        let after = app.settled_past(commits);
        assert_eq!(after - commits, 1, "one digit is as wide as another");
        app.tx.send(Msg::Nothing).expect("the app is running");
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(app.commits(), after, "nothing changed");
        commits = after;
    }
}

/// A popup has nothing to be painted into until the compositor configures it,
/// which happens while its window is asleep.
#[test]
fn a_popup_of_an_idle_window_is_painted_once_it_is_configured() {
    let app = Running::start("plain");
    let before = app.settled();
    app.tx.send(Msg::Open).expect("the app is running");
    let after = app.settled_past(before);
    // The popup alone: the message changed nothing in the window.
    assert!(after - before <= 2, "{} commits", after - before);
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(app.commits(), after, "an idle popup committed again");
}

/// An app that asks for no size is told so in the log, and goes on.
// Mutation check: have the loop return the error.
#[test]
fn a_popup_that_is_to_have_no_size_does_not_end_the_app() {
    let app = Running::start("sizeless");
    let before = app.settled();
    app.tx.send(Msg::Open).expect("the app is running");
    let open = app.settled_past(before);
    app.tx.send(Msg::Toggle).expect("the app is running");
    app.settled_past(open);
}

/// Its icons are of the scale of the output, as those of the window are.
// Mutation check: paint the window alone.
#[test]
fn a_popup_is_painted_again_at_another_scale() {
    let [alone, with_popup] = [false, true].map(|has_popup| {
        let app = Running::start("plain");
        let mut before = app.settled();
        if has_popup {
            app.tx.send(Msg::Open).expect("the app is running");
            before = app.settled_past(before);
        }
        let scale = OutputChange::Scale(2.0);
        let socket = &app.compositor.socket;
        let output = OutputManagerClient::outputs(socket).remove(0);
        OutputManagerClient::apply(socket, &output.name, scale);
        app.settled_past(before) - before
    });
    assert!(with_popup > alone, "{with_popup} commits, and {alone}");
}

/// The widget draws the ring itself, where the layout of the frame before had the separator.
// Mutation check: have `PanedC::tick` say nothing of the new place.
#[test]
fn the_ring_of_a_paned_goes_with_its_separator() {
    const KEY_RIGHT: u32 = 106;
    const KEY_END: u32 = 107;
    let app = Running::start("paned");
    let mut keyboard = VirtualKeyboardClient::spawn(&app.compositor.socket);
    let mut screen = ScreencopyClient::spawn(&app.compositor.socket);
    // Where the separator is, and the first and last column of the ring.
    let mut columns = || {
        let frame = screen.capture();
        let (width, height) = (frame.width as usize, frame.height as usize);
        let all = (0..height).flat_map(|y| (0..width).map(move |x| (x, y)));
        let blue: Vec<_> = all
            .filter(|(x, y)| frame.rgb(*x, *y) == [0, 0, 255])
            .collect();
        let (at, y) = *blue.get(blue.len() / 2).expect("the separator");
        let near = at.saturating_sub(12)..(at + 13).min(width);
        let mut ring = near.filter(|x| *x != at && frame.rgb(*x, y) != [255; 3]);
        let first = ring.next().expect("a ring");
        (at, first, ring.next_back().expect("its other side"))
    };
    let mut commits = app.settled();
    // A key sent before the app has heard of the keyboard is lost.
    let deadline = Instant::now() + Duration::from_secs(20);
    while app.commits() == commits {
        assert!(Instant::now() < deadline, "no key reached the app");
        keyboard.key_press(KEY_RIGHT);
        std::thread::sleep(Duration::from_millis(200));
    }
    commits = app.settled();
    let mut last = columns().0;
    for key in [KEY_RIGHT, KEY_RIGHT, KEY_END] {
        keyboard.key_press(key);
        commits = app.settled_past(commits);
        let (at, first, end) = columns();
        assert!(at > last, "the separator moved");
        assert_eq!((at - first, end - at), (4, 4), "from {last} to {at}");
        last = at;
    }
}
