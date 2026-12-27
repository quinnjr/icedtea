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

use icedtea_harness::Compositor;
use icedtea_ui::css::cascade::CompiledSheet;
use icedtea_ui::layout::Rect;
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::builders::{box_, button};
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
.spinning { animation: spin 300ms linear infinite; }
";

struct Running {
    _compositor: Compositor,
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
                |on: &mut bool, msg: Msg| match msg {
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
                    Msg::Opened(_) | Msg::Nothing => Cmd::None,
                },
                move |on: &bool| -> View<Msg> {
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
            _compositor: compositor,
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
    app.tx.send(Msg::Toggle).expect("the app is running");
    // The delay runs from when the message was handled, so nothing committed
    // this late is what it did at once. Without the end there is nothing.
    let sent = Instant::now();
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
