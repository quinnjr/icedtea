//! Whose signals the panel's client goes by, and from when on.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::time::Duration;

use icedtea_bus::Connection;
use icedtea_contract::{
    COMPOSITOR_BUS_NAME, COMPOSITOR_IFACE, COMPOSITOR_PATH, Rectangle, ScreenLayout, Snapshot,
    WindowId, WindowInfo,
};
use icedtea_shell::compositor_client;
use icedtea_shell::taskbar::CompositorUpdate;

const LONG: Duration = Duration::from_secs(20);

fn window(id: u32) -> WindowInfo {
    WindowInfo {
        id: WindowId(id),
        app_id: "foot".to_string(),
        title: String::new(),
        pid: 1,
        workspace: 0,
        geometry: Rectangle {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        },
        maximized: false,
        minimized: false,
        fullscreen: false,
        focused: false,
        attention: false,
    }
}

/// Tells when it is asked for its state, which has one window, and answers when it is let.
struct Fake {
    seq: u64,
    window: u32,
    asked: crossbeam_channel::Sender<()>,
    may_answer: crossbeam_channel::Receiver<()>,
}

#[zbus::interface(name = "org.icedtea.Compositor")]
impl Fake {
    fn get_state(&self) -> Snapshot {
        let _ = self.asked.send(());
        let _ = self.may_answer.recv();
        Snapshot {
            seq: self.seq,
            windows: vec![window(self.window)],
            workspaces: Vec::new(),
            active_workspace: 0,
            ime_active: false,
            keyboard_layout: None,
            shortcuts_inhibited: false,
            cursor_visible: false,
            cursor_pos: None,
            touch_active: false,
        }
    }
    fn screen_layout(&self) -> ScreenLayout {
        layout()
    }
}

fn layout() -> ScreenLayout {
    ScreenLayout {
        screens: vec![window(1).geometry],
        stack: vec![WindowId(7), WindowId(2)],
    }
}

fn connect(address: &str) -> Connection {
    icedtea_bus::connect(zbus::connection::Builder::address(address)).expect("a connection")
}

fn emit<B: serde::Serialize + zbus::DynamicType>(
    from: &Connection,
    to: Option<&str>,
    member: &str,
    body: &B,
) {
    from.emit_signal(to, COMPOSITOR_PATH, COMPOSITOR_IFACE, member, body)
        .expect("emit");
}

/// The compositor takes its time to answer, someone else sends the same signals to all and to
/// the panel alone, and then there is another compositor.
// Mutation check: do not look at who sent it; ask for the state first; go by signals that the
// state has; have it be that of the first compositor for ever.
#[test]
fn only_the_compositor_says_what_windows_there_are() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    let (asked, is_asked) = crossbeam_channel::unbounded();
    let (answer, may_answer) = crossbeam_channel::unbounded();
    let compositor = |seq, window| {
        let fake = Fake {
            seq,
            window,
            asked: asked.clone(),
            may_answer: may_answer.clone(),
        };
        icedtea_bus::connect(
            zbus::connection::Builder::address(bus.address.as_str())
                .serve_at(COMPOSITOR_PATH, fake)
                .name(COMPOSITOR_BUS_NAME),
        )
        .expect("a compositor")
    };
    let first = compositor(5, 1);
    let someone_else = connect(&bus.address);
    let forge = || {
        let forged = (100u64, window(66));
        emit(&someone_else, None, "WindowOpened", &forged);
        let names = icedtea_bus::block_on(async {
            let bus = zbus::fdo::DBusProxy::new(someone_else.inner()).await?;
            bus.list_names().await
        })
        .expect("the names");
        for name in names.iter().filter(|name| name.starts_with(':')) {
            emit(&someone_else, Some(name.as_str()), "WindowOpened", &forged);
        }
    };

    let (tx, updates) = async_channel::unbounded();
    let address = bus.address.clone();
    std::thread::spawn(move || icedtea_bus::block_on(compositor_client::run(tx, Some(&address))));
    let next = || {
        let start = std::time::Instant::now();
        loop {
            match updates.try_recv() {
                Ok(update) => return update,
                Err(_) => assert!(start.elapsed() < LONG, "nothing came"),
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    };

    is_asked.recv_timeout(LONG).expect("it asks");
    forge();
    emit(&first, None, "GestureBegan", &4u64);
    emit(&first, None, "PressedOutside", &4u64);
    emit(&first, None, "StartMenuRequested", &4u64);
    emit(&first, None, "TrayRequested", &4u64);
    emit(&first, None, "StartMenuDismissed", &4u64);
    emit(&first, None, "SessionLockChanged", &(4u64, false));
    emit(&first, None, "SessionLockChanged", &(4u64, true));
    // This one is over by the time of the state.
    emit(&first, None, "WindowOpened", &(5u64, window(9)));
    emit(&first, None, "WindowOpened", &(6u64, window(2)));
    std::thread::sleep(Duration::from_millis(200));
    assert!(updates.is_empty(), "the state comes first");
    answer.send(()).expect("answer");
    let CompositorUpdate::Snapshot(state) = next() else {
        panic!("not the state");
    };
    assert_eq!(state.windows, [window(1)]);
    assert!(matches!(next(), CompositorUpdate::GestureBegan));
    assert!(matches!(next(), CompositorUpdate::PressedOutside));
    assert!(matches!(next(), CompositorUpdate::StartMenuRequested(4)));
    assert!(matches!(next(), CompositorUpdate::TrayRequested(4)));
    assert!(matches!(next(), CompositorUpdate::StartMenuDismissed(4)));
    assert!(matches!(next(), CompositorUpdate::Locked));
    assert!(matches!(next(), CompositorUpdate::Opened(it) if it.id == WindowId(2)));
    forge();
    emit(&first, None, "WindowClosed", &(7u64, 2u32));
    assert!(matches!(next(), CompositorUpdate::Closed(2)));
    // One from before the state is in it.
    emit(&first, None, "ShortcutsInhibited", &(5u64, false));
    emit(&first, None, "ShortcutsInhibited", &(8u64, true));
    assert!(matches!(next(), CompositorUpdate::ShortcutsInhibited(true)));
    emit(&first, None, "ScreensChanged", &9u64);
    assert!(matches!(next(), CompositorUpdate::ScreensChanged));

    first.close().expect("it ends");
    let second = compositor(1, 3);
    emit(&second, None, "WindowOpened", &(2u64, window(4)));
    answer.send(()).expect("answer");
    let CompositorUpdate::Snapshot(state) = next() else {
        panic!("not the state");
    };
    assert_eq!(state.windows, [window(3)]);
    assert!(matches!(next(), CompositorUpdate::Opened(it) if it.id == WindowId(4)));
    forge();
    emit(&second, None, "WindowClosed", &(3u64, 4u32));
    assert!(matches!(next(), CompositorUpdate::Closed(4)));
}

/// The bus drops the panel, which says so instead of showing the last windows for ever.
// Mutation check: return as if the panel was gone.
#[test]
fn a_connection_for_the_signals_that_is_lost_is_an_error() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    let (asked, _is_asked) = crossbeam_channel::unbounded();
    let (answer, may_answer) = crossbeam_channel::unbounded();
    let fake = Fake {
        seq: 1,
        window: 1,
        asked,
        may_answer,
    };
    let _compositor = icedtea_bus::connect(
        zbus::connection::Builder::address(bus.address.as_str())
            .serve_at(COMPOSITOR_PATH, fake)
            .name(COMPOSITOR_BUS_NAME),
    )
    .expect("a compositor");
    answer.send(()).expect("answer");
    let (tx, updates) = async_channel::unbounded();
    let address = bus.address.clone();
    let (ended, has_ended) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = ended.send(icedtea_bus::block_on(compositor_client::run(
            tx,
            Some(&address),
        )));
    });
    let first = updates.recv_blocking().expect("the state");
    assert!(matches!(first, CompositorUpdate::Snapshot(_)));
    drop(bus);
    let result = has_ended.recv_timeout(LONG).expect("it ends");
    assert!(result.is_err());
}

const ENDS_WITH: &str = "ICEDTEA_TEST_ENDS_WITH";

/// The process ends as a failure, which its unit starts again, along with the connection that
/// the commands go over, and not before.
// Mutation check: do not wait for it; end as if all were well.
#[test]
fn the_shell_ends_with_the_connection_for_its_commands() {
    if let Ok(address) = std::env::var(ENDS_WITH) {
        let conn = connect(&address);
        compositor_client::end_with(conn.clone(), "a test");
        std::thread::sleep(Duration::from_millis(300));
        println!("it is still there");
        conn.close().expect("close");
        std::thread::sleep(LONG);
        return;
    }
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    let ended = std::process::Command::new(std::env::current_exe().expect("this test"))
        .args(["--exact", "--nocapture"])
        .arg("the_shell_ends_with_the_connection_for_its_commands")
        .env(ENDS_WITH, &bus.address)
        .output()
        .expect("run it");
    assert_eq!(ended.status.code(), Some(1), "{ended:?}");
    let said = String::from_utf8_lossy(&ended.stdout);
    assert!(said.contains("it is still there"), "{said}");
}

/// The answer for the workspaces' popup comes from the compositor, on another thread; one that
/// does not know the question, or that is not there, is answer enough.
// Mutation check: ask for another member; drop the reply with an error.
#[test]
fn the_layout_is_that_of_the_compositor() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    let ask = || {
        let (tx, answer) = std::sync::mpsc::channel();
        compositor_client::ask_layout(connect(&bus.address), move |found| {
            let _ = tx.send(found);
        });
        answer.recv_timeout(LONG).expect("an answer")
    };
    assert_eq!(ask(), None, "there is none");
    let (asked, _asked) = crossbeam_channel::unbounded();
    let (_let, may_answer) = crossbeam_channel::unbounded();
    let fake = Fake {
        seq: 0,
        window: 1,
        asked,
        may_answer,
    };
    let _compositor = icedtea_bus::connect(
        zbus::connection::Builder::address(bus.address.as_str())
            .serve_at(COMPOSITOR_PATH, fake)
            .name(COMPOSITOR_BUS_NAME),
    )
    .expect("a compositor");
    assert_eq!(ask(), Some(layout()));
}
