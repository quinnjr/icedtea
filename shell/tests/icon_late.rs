//! The bar, the Start menu and any other window while the helpers that draw their icons are slow,
//! killed or cannot be started: no frame waits for one, and the icons come by
//! themselves afterwards, to a surface that nothing else wakes.

#[path = "../../icons/tests/support/late.rs"]
mod late;
mod support;

use std::rc::Rc;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_harness::{Compositor, ScreencopyClient};
use icedtea_shell::app_icon::{BarIcons, IconWorker, START_ICON, app_image};
use icedtea_shell::launcher::resolve_taskbar_pins;
use icedtea_shell::launcher_view::{self, LauncherModel, LauncherMsg};
use icedtea_shell::panel::{self, Msg, PanelModel};
use icedtea_ui::gallery::Theme;
use icedtea_ui::icons::desktop::{AppIcon, AppIcons};
use icedtea_ui::icons::{Look, helper};
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::{App, Cmd, Inbox, InboxSender};
use icedtea_ui::window::{SurfaceSpec, Window};
use late::{Fault, Late};
use support::{MockClip, MockWm, TempDir};

const APP: &str = "late-app";

/// How long the helpers are no good: well after the second try.
const LATE: Duration = Duration::from_secs(3);

/// How many pixels of the screen are the app's icon.
fn shown(screen: &mut ScreencopyClient) -> usize {
    let frame = screen.capture();
    let all =
        (0..frame.height as usize).flat_map(|y| (0..frame.width as usize).map(move |x| (x, y)));
    all.filter(|(x, y)| frame.rgb(*x, *y) == late::COLOUR)
        .count()
}

/// Run `app` under a compositor with helpers that have a `fault`.
fn icons_come_by_themselves<M: 'static, M1: Clone + std::fmt::Debug + Send + 'static>(
    fault: Fault,
    spec: SurfaceSpec,
    app: impl FnOnce(IconWorker, Inbox<M1>) -> App<M, M1> + Send + 'static,
    tick: M1,
) {
    let home = TempDir::new("late");
    let late = Late::install(home.path(), fault, APP, &[START_ICON]);
    let compositor = Compositor::spawn();
    let socket = compositor.socket_path();
    let frames = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&frames);
    let (ready, inbox): (Sender<InboxSender<M1>>, _) = channel();
    std::thread::spawn(move || {
        let sheet = icedtea_shell::style::sheet_for(Theme::Dark);
        let window = Window::open_at_path(&socket, spec, sheet, FontDatabase::new());
        let window = window.expect("a surface");
        let (inbox, sender) = Inbox::new().expect("an inbox");
        let worker = IconWorker::new(AppIcons::from_env);
        let app = app(worker, inbox).on_frame(move |_| {
            seen.lock().expect("no panic").push(Instant::now());
        });
        ready.send(sender).expect("the test goes on");
        app.run(window).expect("runs");
    });
    let sender = inbox
        .recv_timeout(Duration::from_secs(30))
        .expect("it runs");
    let mut screen = ScreencopyClient::spawn(&compositor.socket);
    let frames_in = |time: Duration| {
        frames.lock().expect("no panic").clear();
        let end = Instant::now() + time;
        while Instant::now() < end {
            sender.send(tick.clone()).expect("it runs");
            std::thread::sleep(Duration::from_millis(20));
        }
        let frames = frames.lock().expect("no panic");
        let mut gaps: Vec<Duration> = frames.windows(2).map(|two| two[1] - two[0]).collect();
        assert!(!gaps.is_empty(), "no two frames in {time:?}");
        gaps.sort_unstable();
        gaps
    };
    let late_ones = frames_in(LATE);
    assert_eq!(shown(&mut screen), 0, "no helper has drawn anything");
    late.is_well();
    let end = Instant::now() + Duration::from_secs(40);
    while shown(&mut screen) == 0 {
        assert!(Instant::now() < end, "the icon never came");
        std::thread::sleep(Duration::from_millis(50));
    }
    let good_ones = frames_in(LATE);
    let of = |gaps: &[Duration]| (gaps.len(), gaps[gaps.len() / 2], gaps[gaps.len() - 1]);
    eprintln!("late: {:.1?}, good: {:.1?}", of(&late_ones), of(&good_ones));
    // A frame that waited for a helper would take the half second or more that
    // a slow one is given, for each of several icons. How long one takes that
    // does not wait is for the machine to say.
    let (_, _, worst) = of(&late_ones);
    let (_, usual, _) = of(&good_ones);
    assert!(
        worst < usual * 2 + Duration::from_millis(400),
        "{worst:?}, {usual:?}"
    );
}

fn the_bar(fault: Fault) {
    // The first look at the clock reads the time zones from the disk, however long
    // that takes. It is not what is timed here.
    let _ = jiff::Zoned::now();
    let app = |worker: IconWorker, inbox: Inbox<Msg>| {
        let wm = Rc::new(MockWm::default());
        let mut model = PanelModel::new(wm, Rc::new(MockClip::default()));
        let dirs = icedtea_shell::launcher::default_dirs();
        model.taskbar_pinned = resolve_taskbar_pins(&[APP.to_owned()], &dirs);
        let sender = inbox.sender();
        model.icons = BarIcons::new(worker.client(move |found| {
            let _ = sender.send(Msg::IconsResolved(found));
        }));
        panel::sync_icons(&mut model);
        App::new(model, panel::update, panel::view).with_inbox(inbox)
    };
    icons_come_by_themselves(fault, panel::spec("top"), app, Msg::Tick);
}

fn the_menu(fault: Fault) {
    let app = |worker: IconWorker, inbox: Inbox<LauncherMsg>| {
        let mut model = LauncherModel::new(Rc::new(MockWm::default()));
        let sender = inbox.sender();
        model.icons = Some(worker.client(move |found| {
            let _ = sender.send(LauncherMsg::IconsResolved(found));
        }));
        model.open();
        App::new(model, launcher_view::update, launcher_view::view).with_inbox(inbox)
    };
    let spec = launcher_view::spec("top");
    icons_come_by_themselves(fault, spec, app, LauncherMsg::Ignore);
}

/// A window with an icon and nobody but itself to wake it.
fn the_window(fault: Fault) {
    let app = |_: IconWorker, inbox: Inbox<()>| {
        let home = std::env::var_os("HOME").expect("set");
        let icon = AppIcon::Path(std::path::Path::new(&home).join("app.png"));
        App::new((), |(), ()| Cmd::None, move |()| app_image(Some(&icon), 32)).with_inbox(inbox)
    };
    icons_come_by_themselves(fault, launcher_view::spec("top"), app, ());
}

/// An icon that comes ends the window's wait and is a reason to paint, whatever
/// else a loop paints for.
///
/// Mutation check: do not send the window the news, or do not take it for one
/// to paint.
#[test]
fn an_icon_wakes_its_window() {
    let home = TempDir::new("late");
    let late = Late::install(home.path(), Fault::Killed, APP, &[]);
    let compositor = Compositor::spawn();
    let sheet = icedtea_shell::style::sheet_for(Theme::Dark);
    let spec = launcher_view::spec("top");
    let window = Window::open_at_path(compositor.socket_path(), spec, sheet, FontDatabase::new());
    let mut window = window.expect("a surface");
    let icon = AppIcon::Path(home.path().join("app.png"));
    let mut quiet = 0;
    while quiet < 3 {
        let batch = window.pump(Some(Duration::from_millis(100))).expect("runs");
        let painted = window.render().expect("painted");
        quiet = if painted || !batch.is_empty() {
            0
        } else {
            quiet + 1
        };
    }
    assert_eq!(window.icons().look(&icon, 32, 1), Look::Soon);
    late.is_well();
    let end = Instant::now() + Duration::from_secs(20);
    while !matches!(window.icons().look(&icon, 32, 1), Look::Picture(_)) {
        assert!(Instant::now() < end, "nothing came");
        let began = Instant::now();
        window.pump(Some(Duration::from_secs(20))).expect("runs");
        assert!(began.elapsed() < Duration::from_secs(15), "it slept on");
        assert!(window.render().expect("painted"), "it is news");
    }
}

/// Mutation check: have `look` wait for the helper; or do not wake the window
/// when an icon comes; or do not tell the worker.
#[test]
fn a_window_has_its_icon_after_slow_helpers() {
    the_window(Fault::Slow);
}

#[test]
fn a_window_has_its_icon_after_killed_helpers() {
    the_window(Fault::Killed);
}

#[test]
fn a_window_has_its_icon_after_helpers_that_did_not_start() {
    the_window(Fault::Refused);
}

#[test]
fn the_bar_has_its_icons_after_slow_helpers() {
    the_bar(Fault::Slow);
}

#[test]
fn the_bar_has_its_icons_after_killed_helpers() {
    the_bar(Fault::Killed);
}

#[test]
fn the_bar_has_its_icons_after_helpers_that_did_not_start() {
    the_bar(Fault::Refused);
}

#[test]
fn the_menu_has_its_icons_after_slow_helpers() {
    the_menu(Fault::Slow);
}

#[test]
fn the_menu_has_its_icons_after_killed_helpers() {
    the_menu(Fault::Killed);
}

#[test]
fn the_menu_has_its_icons_after_helpers_that_did_not_start() {
    the_menu(Fault::Refused);
}
