//! What goes on by itself in a window can wait until somebody sees it ([`Cmd::WhenSeen`]), and is
//! never left waiting once somebody does.

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use icedtea_harness::{Compositor, DbCommand, SessionLockClient};
use icedtea_ui::css::cascade::CompiledSheet;
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::builders::label;
use icedtea_ui::view::{App, Cmd, Inbox};
use icedtea_ui::window::{Role, SurfaceSpec, Window};

#[derive(Clone, Debug)]
enum Msg {
    Start,
    Seen,
}

/// A window that goes on, and shows something else if `is_new`, whenever it was seen. This counts
/// how often that was.
fn window(compositor: &Compositor, is_new: bool) -> Arc<AtomicU64> {
    let socket = compositor.socket_path().to_path_buf();
    let count = Arc::new(AtomicU64::new(0));
    let counted = Arc::clone(&count);
    std::thread::spawn(move || {
        let spec = SurfaceSpec {
            role: Role::Toplevel,
            size: (200, 60),
            title: "seen".to_owned(),
            app_id: "org.icedtea.Seen".to_owned(),
        };
        let sheet = CompiledSheet::compile("window { background-color: #ffffff; }");
        let window = Window::open_at_path(&socket, spec, sheet, FontDatabase::new());
        let (inbox, tx) = Inbox::<Msg>::new().expect("an inbox");
        tx.send(Msg::Start).expect("it is there");
        let update = move |shown: &mut u64, msg: Msg| {
            if matches!(msg, Msg::Seen) {
                let seen = counted.fetch_add(1, Ordering::Relaxed) + 1;
                *shown = if is_new { seen } else { 0 };
            }
            Cmd::WhenSeen(Rc::new(|| Msg::Seen))
        };
        let _ = App::new(0, update, |shown: &u64| label(&shown.to_string()))
            .with_inbox(inbox)
            .run(window.expect("the window opens"));
    });
    count
}

fn goes_on(count: &AtomicU64, when: &str) {
    let (before, start) = (count.load(Ordering::Relaxed), Instant::now());
    while count.load(Ordering::Relaxed) < before + 3 {
        assert!(start.elapsed() < Duration::from_secs(20), "stuck: {when}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn rests(count: &AtomicU64, when: &str) {
    // What was on its way, and what it is told on going.
    std::thread::sleep(Duration::from_millis(500));
    let before = count.load(Ordering::Relaxed);
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(count.load(Ordering::Relaxed), before, "{when}");
}

/// Whether there is anything new to paint, or not.
// Mutation checks: fire on the next pass of the loop; ask for no frame if nothing was painted.
#[test]
fn a_window_goes_on_only_while_it_is_seen() {
    for is_new in [true, false] {
        let compositor = Compositor::spawn();
        let count = window(&compositor, is_new);
        goes_on(&count, "at first");
        let id = compositor.snapshot().windows[0].id;
        compositor.send(DbCommand::Minimize(id, true));
        rests(&count, "minimised");
        compositor.send(DbCommand::Minimize(id, false));
        goes_on(&count, "shown again");
        compositor.send(DbCommand::SetWorkspace(1));
        rests(&count, "on another workspace");
        compositor.send(DbCommand::SetWorkspace(0));
        goes_on(&count, "back from another workspace");
        let mut locker = SessionLockClient::spawn(&compositor.socket);
        locker.lock();
        assert!(locker.wait_locked());
        rests(&count, "locked");
        locker.unlock();
        goes_on(&count, "unlocked");
    }
}
