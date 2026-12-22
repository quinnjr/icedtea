//! A locked session stays locked whatever becomes of the compositor, and never
//! without a way out. These are the compositor's rows of the lock table in
//! `docs/superpowers/specs/2026-09-19-de-session-vm-design.md`.

#[path = "support/binary.rs"]
mod binary;

use std::path::Path;
use std::time::{Duration, Instant};

use binary::{Killed, bus, command, exit, wait_for};
use icedtea_contract::{COMPOSITOR_BUS_NAME, COMPOSITOR_IFACE, COMPOSITOR_PATH};
use icedtea_harness::{
    CapturedFrame, OutputChange, OutputManagerClient, OutputPowerClient, ScreencopyClient,
    SessionLockClient, VirtualKeyboardClient, runtime_dir,
};
use zbus::blocking::Connection;

const KEY_LEFTCTRL: u32 = 29;
const KEY_LEFTALT: u32 = 56;
const KEY_DELETE: u32 = 111;

/// One login: what outlives a compositor.
struct Session {
    _bus: Killed,
    address: String,
    conn: Connection,
    /// The unit's `RuntimeDirectory=`.
    unit_dir: tempfile::TempDir,
}

impl Session {
    fn new() -> Option<Self> {
        let (bus, address) = bus()?;
        let conn = zbus::blocking::connection::Builder::address(address.as_str())
            .and_then(|builder| builder.build())
            .expect("connect to the bus");
        Some(Self {
            _bus: bus,
            address,
            conn,
            unit_dir: tempfile::tempdir().expect("tempdir"),
        })
    }

    /// Start a compositor, as systemd would after a crash as well, and return it
    /// with the socket it serves.
    fn start(&self) -> (Killed, String) {
        self.start_with_outputs(1)
    }

    fn start_with_outputs(&self, outputs: u32) -> (Killed, String) {
        let mut compositor = command(runtime_dir(), "headless", &self.address);
        compositor.env("WLR_HEADLESS_OUTPUTS", outputs.to_string());
        compositor.env("RUNTIME_DIRECTORY", self.unit_dir.path());
        let mut compositor = Killed(compositor.spawn().expect("spawn the compositor"));
        let socket = wait_for("the compositor to serve", || {
            if let Some(status) = compositor.0.try_wait().expect("wait") {
                panic!("the compositor ended: {status}");
            }
            self.call::<String>("WaylandDisplay")
        });
        (compositor, socket)
    }

    fn call<T>(&self, member: &str) -> Option<T>
    where
        T: serde::de::DeserializeOwned + zbus::zvariant::Type,
    {
        self.conn
            .call_method(
                Some(COMPOSITOR_BUS_NAME),
                COMPOSITOR_PATH,
                Some(COMPOSITOR_IFACE),
                member,
                &(),
            )
            .ok()?
            .body()
            .deserialize()
            .ok()
    }

    /// Whether it is locked, and has a lock screen.
    fn lock_screen(&self) -> (bool, bool) {
        self.call("LockScreen").expect("the lock state")
    }

    fn crash(&self, compositor: Killed) {
        drop(compositor);
        wait_for("the bus to notice", || {
            self.call::<bool>("IsLocked").is_none().then_some(())
        });
    }
}

/// Whether nothing but black is on the screen.
fn is_black(socket: &str) -> bool {
    let frame = ScreencopyClient::spawn(socket).capture();
    frame
        .bytes
        .as_chunks::<4>()
        .0
        .iter()
        .all(|pixel| pixel[..3] == [0, 0, 0])
}

fn locked_by_a_locker(socket: &str) -> SessionLockClient {
    let mut locker = SessionLockClient::spawn(socket);
    locker.lock();
    assert!(locker.wait_locked(), "never locked");
    locker
}

fn unlock(session: &Session, mut locker: SessionLockClient) {
    locker.unlock();
    wait_for("the unlock", || {
        (session.lock_screen() == (false, false)).then_some(())
    });
}

fn press_ctrl_alt_delete(keyboard: &mut VirtualKeyboardClient) {
    keyboard.key_down(KEY_LEFTCTRL);
    keyboard.key_down(KEY_LEFTALT);
    keyboard.key_press(KEY_DELETE);
    keyboard.key_up(KEY_LEFTALT);
    keyboard.key_up(KEY_LEFTCTRL);
    keyboard.pump();
}

#[test]
fn a_compositor_that_crashed_while_locked_comes_back_locked() {
    let Some(session) = Session::new() else {
        return;
    };
    let (compositor, socket) = session.start();
    assert_eq!(session.lock_screen(), (false, false));
    assert!(!is_black(&socket), "control: the desktop is not black");
    let locker = locked_by_a_locker(&socket);
    assert_eq!(session.lock_screen(), (true, true));

    session.crash(compositor);
    drop(locker);
    // More than once, and with nobody unlocking in between.
    for _ in 0..3 {
        let (compositor, socket) = session.start();
        assert_eq!(session.lock_screen(), (true, false));
        assert_eq!(session.call("IsLocked"), Some(true));
        assert!(is_black(&socket), "the desktop shows");
        session.crash(compositor);
    }

    // A new locker takes over, and can unlock, which is remembered as well.
    let (compositor, socket) = session.start();
    let locker = locked_by_a_locker(&socket);
    assert_eq!(session.lock_screen(), (true, true));
    unlock(&session, locker);
    assert!(!is_black(&socket), "the desktop is back");
    session.crash(compositor);
    let (_compositor, socket) = session.start();
    assert_eq!(session.lock_screen(), (false, false));
    assert!(!is_black(&socket));
}

/// The moments around it: a lock that is asked for and not on every screen yet
/// counts, and one that was given up does not.
#[test]
fn a_crash_while_locking_leaves_it_locked() {
    let Some(session) = Session::new() else {
        return;
    };
    let (compositor, socket) = session.start();
    let mut locker = SessionLockClient::spawn(&socket);
    locker.lock();
    wait_for("the request", || session.lock_screen().0.then_some(()));
    session.crash(compositor);
    let (_compositor, socket) = session.start();
    assert_eq!(session.lock_screen(), (true, false));
    assert!(is_black(&socket));
}

#[test]
fn a_record_that_is_damaged_means_locked() {
    let Some(session) = Session::new() else {
        return;
    };
    std::fs::write(session.unit_dir.path().join("session-lock"), "?").expect("write");
    let (_compositor, socket) = session.start();
    assert_eq!(session.lock_screen(), (true, false));
    assert!(is_black(&socket));
}

/// The first client there can be finds the session locked: it is let in after
/// the lock, not along with it.
#[test]
fn no_client_is_served_before_the_lock() {
    let Some(session) = Session::new() else {
        return;
    };
    std::fs::write(session.unit_dir.path().join("session-lock"), "locked  ").expect("write");
    for _ in 0..10 {
        let before = sockets(runtime_dir());
        let mut compositor = command(runtime_dir(), "headless", &session.address);
        compositor.env("RUNTIME_DIRECTORY", session.unit_dir.path());
        let compositor = Killed(compositor.spawn().expect("spawn the compositor"));
        let deadline = Instant::now() + Duration::from_secs(20);
        let socket = loop {
            let new = sockets(runtime_dir())
                .into_iter()
                .find(|name| !before.contains(name));
            if let Some(name) = new
                && std::os::unix::net::UnixStream::connect(runtime_dir().join(&name)).is_ok()
            {
                break name;
            }
            assert!(Instant::now() < deadline, "no socket");
        };
        assert!(is_black(&socket), "the desktop shows");
        assert_eq!(
            std::fs::read_dir(session.unit_dir.path())
                .expect("the unit's directory")
                .count(),
            1,
            "the private socket is still there"
        );
        drop(compositor);
        for suffix in ["", ".lock"] {
            let _ = std::fs::remove_file(runtime_dir().join(format!("{socket}{suffix}")));
        }
    }
}

fn sockets(dir: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(dir).expect("the runtime directory");
    entries
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("wayland-") && !name.ends_with(".lock"))
        .collect()
}

/// A crashed locker leaves the screen black. If no other comes, it says why, and
/// lets the user log out; before that, and with a lock screen, it does not.
#[test]
fn without_a_lock_screen_the_user_is_told_and_can_log_out() {
    let Some(session) = Session::new() else {
        return;
    };
    let (mut compositor, socket) = session.start();
    let mut keyboard = VirtualKeyboardClient::spawn(&socket);
    let locker = locked_by_a_locker(&socket);
    std::thread::sleep(Duration::from_secs(5));
    press_ctrl_alt_delete(&mut keyboard);
    assert_eq!(session.lock_screen(), (true, true), "it has a lock screen");

    drop(locker);
    wait_for("the locker to be missed", || {
        (session.lock_screen() == (true, false)).then_some(())
    });
    press_ctrl_alt_delete(&mut keyboard);
    assert!(is_black(&socket), "too early to complain");
    assert_eq!(session.lock_screen(), (true, false), "or to log out");
    wait_for("the notice", || (!is_black(&socket)).then_some(()));

    // A locker that comes after all takes it away.
    let locker = locked_by_a_locker(&socket);
    press_ctrl_alt_delete(&mut keyboard);
    assert_eq!(session.lock_screen(), (true, true));
    drop(locker);
    wait_for("the locker to be missed", || {
        (session.lock_screen() == (true, false)).then_some(())
    });
    assert!(is_black(&socket), "the old notice is gone");
    wait_for("the notice, again", || (!is_black(&socket)).then_some(()));
    press_ctrl_alt_delete(&mut keyboard);
    assert_eq!(exit(&mut compositor).code(), Some(0), "logged out");
}

/// Whether an output shows any of the desktop, which has colors. The notice and
/// the lock screen of these tests have none.
fn desktop_shows(socket: &str) -> Vec<bool> {
    let frames = ScreencopyClient::spawn(socket).capture_all();
    frames
        .iter()
        .map(|frame| {
            frame
                .bytes
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[0] != pixel[1] || pixel[1] != pixel[2])
        })
        .collect()
}

/// Everything that can happen to the outputs of a locked session.
const CHANGES: [(&str, OutputChange); 8] = [
    ("HEADLESS-2", OutputChange::Enable),
    ("HEADLESS-2", OutputChange::Resize(2560, 1600)),
    ("HEADLESS-2", OutputChange::Scale(0.5)),
    ("HEADLESS-2", OutputChange::Move(-7000, -5000)),
    ("HEADLESS-1", OutputChange::Resize(1920, 1200)),
    ("HEADLESS-1", OutputChange::Move(9000, 4000)),
    ("HEADLESS-2", OutputChange::Disable),
    ("HEADLESS-2", OutputChange::Enable),
];

/// With a locker that does nothing about them.
#[test]
fn outputs_that_change_while_locked_show_nothing() {
    let Some(session) = Session::new() else {
        return;
    };
    let (_compositor, socket) = session.start_with_outputs(2);
    assert_eq!(desktop_shows(&socket), [true, true], "control");
    OutputManagerClient::apply(&socket, "HEADLESS-2", OutputChange::Disable);
    let locker = locked_by_a_locker(&socket);
    for (name, change) in CHANGES {
        OutputManagerClient::apply(&socket, name, change);
        let shows = desktop_shows(&socket);
        assert!(!shows.contains(&true), "{name} {change:?}: {shows:?}");
    }
    assert_eq!(session.lock_screen(), (true, true));
    drop(locker);
    // A new locker, that is there for both.
    let locker = locked_by_a_locker(&socket);
    unlock(&session, locker);
    assert_eq!(desktop_shows(&socket), [true, true], "it is back");
}

/// With a locker that is gone. The notice is on every output there is.
#[test]
fn outputs_that_change_without_a_locker_show_the_notice_only() {
    let Some(session) = Session::new() else {
        return;
    };
    let (compositor, socket) = session.start_with_outputs(2);
    OutputManagerClient::apply(&socket, "HEADLESS-2", OutputChange::Disable);
    drop(locked_by_a_locker(&socket));
    let noticed = |socket: &str| {
        wait_for("the notice in the middle of both", || {
            let frames = ScreencopyClient::spawn(socket).capture_all();
            let middle = |frame: &CapturedFrame| {
                let pixels = frame.bytes.as_chunks::<4>().0.iter().enumerate();
                let lit = pixels
                    .filter(|(_, pixel)| pixel[0] > 0x80)
                    .map(|(index, _)| index as u32 % frame.width);
                let (left, right) = (lit.clone().min()?, lit.max()?);
                Some((left + right).abs_diff(frame.width) < frame.width / 10)
            };
            let placed = frames.iter().all(|frame| middle(frame) == Some(true));
            (frames.len() == 2 && placed).then_some(())
        });
    };
    let check = |socket: &str| {
        for (name, change) in CHANGES {
            OutputManagerClient::apply(socket, name, change);
            let shows = desktop_shows(socket);
            assert!(!shows.contains(&true), "{name} {change:?}: {shows:?}");
        }
        noticed(socket);
    };
    check(&socket);
    check(&socket);
    // It follows an output that it is already on.
    let (moved, resized) = (
        OutputChange::Move(9100, 4300),
        OutputChange::Resize(1000, 700),
    );
    OutputManagerClient::apply(&socket, "HEADLESS-1", moved);
    OutputManagerClient::apply(&socket, "HEADLESS-1", resized);
    noticed(&socket);
    session.crash(compositor);
    let (_compositor, socket) = session.start_with_outputs(2);
    assert_eq!(desktop_shows(&socket), [false, false]);
    OutputManagerClient::apply(&socket, "HEADLESS-2", OutputChange::Disable);
    check(&socket);
}

/// `wlr` announces a lock only once every output is covered, even one that is
/// off, and a locker that waits for that takes no password. It is lit for that
/// moment, and then as it was.
#[test]
fn an_output_that_is_off_does_not_keep_the_locker_waiting() {
    let Some(session) = Session::new() else {
        return;
    };
    let (compositor, socket) = session.start_with_outputs(2);
    OutputManagerClient::apply(&socket, "HEADLESS-1", OutputChange::Scale(2.0));
    OutputManagerClient::apply(&socket, "HEADLESS-1", OutputChange::Move(3000, 500));
    OutputManagerClient::apply(&socket, "HEADLESS-1", OutputChange::Disable);
    let before = OutputManagerClient::outputs(&socket);
    assert!(before.iter().any(|output| !output.enabled), "{before:?}");
    let as_before = |when: &str| {
        wait_for(when, || {
            let off = desktop_shows(&socket).len() == 1;
            (off && OutputManagerClient::outputs(&socket) == before).then_some(())
        });
    };
    for _ in 0..2 {
        let locker = locked_by_a_locker(&socket);
        as_before("locked");
        unlock(&session, locker);
        as_before("unlocked");
    }

    // One that is gone, or gives up, before it gets that far.
    let mut locker = SessionLockClient::spawn(&socket);
    locker.lock();
    drop(locker);
    as_before("after a crash");
    let idler = SessionLockClient::spawn(&socket).lock_without_covering();
    assert!(!desktop_shows(&socket).contains(&true));
    assert_eq!(OutputManagerClient::outputs(&socket), before, "unannounced");
    as_before("after waiting for long enough");
    drop(idler);

    // Switched on by the user while locked, it stays on.
    let locker = locked_by_a_locker(&socket);
    OutputManagerClient::apply(&socket, "HEADLESS-1", OutputChange::Enable);
    unlock(&session, locker);
    let now = OutputManagerClient::outputs(&socket);
    assert!(now.iter().all(|output| output.enabled), "{now:?}");
    session.crash(compositor);
}

/// Screens go off while nobody is there, which is while it is locked.
#[test]
fn outputs_are_powered_off_and_on_while_locked() {
    let Some(session) = Session::new() else {
        return;
    };
    let (_compositor, socket) = session.start_with_outputs(2);
    let before = OutputManagerClient::outputs(&socket);
    let locker = locked_by_a_locker(&socket);
    let mut power = OutputPowerClient::spawn(&socket, "HEADLESS-2");
    let is_on = || {
        let outputs = OutputManagerClient::outputs(&socket);
        outputs.iter().all(|output| output.enabled)
    };
    for _ in 0..2 {
        power.set(false);
        assert!(!is_on());
        power.set(true);
        assert!(is_on());
        assert!(!desktop_shows(&socket).contains(&true));
    }
    assert_eq!(OutputManagerClient::outputs(&socket), before);

    // Nothing that comes later in a lock switches it on again.
    power.set(false);
    std::thread::sleep(Duration::from_secs(5));
    assert!(!is_on(), "it came on by itself");
    unlock(&session, locker);
    assert!(!is_on(), "it came on with the unlock");
    power.set(true);
    assert_eq!(OutputManagerClient::outputs(&socket), before);
    assert_eq!(desktop_shows(&socket), [true, true]);
}

/// Who asks may put the machine to sleep on the answer, with what the screen
/// shows then for all to see when it wakes up.
#[test]
fn it_is_not_locked_while_an_output_still_shows_the_desktop() {
    let Some(session) = Session::new() else {
        return;
    };
    let (_compositor, socket) = session.start_with_outputs(2);
    OutputManagerClient::apply(&socket, "HEADLESS-2", OutputChange::Slow);
    let is_locked = || session.call::<bool>("IsLocked").expect("the lock state");
    for _ in 0..2 {
        let mut locker = SessionLockClient::spawn(&socket);
        locker.lock();
        wait_for("the request", || session.lock_screen().0.then_some(()));
        assert!(!is_locked(), "the slow output had no frame yet");
        wait_for("the frame", || is_locked().then_some(()));
        assert!(locker.wait_locked(), "never locked");
        // There is no desktop to hide for the next one.
        drop(locker);
        wait_for("the locker to be missed", || {
            (session.lock_screen() == (true, false)).then_some(())
        });
        let locker = locked_by_a_locker(&socket);
        assert!(is_locked());
        unlock(&session, locker);
        assert!(!is_locked());
    }

    // An output that is gone shows nothing.
    let mut locker = SessionLockClient::spawn(&socket);
    locker.lock();
    wait_for("the request", || session.lock_screen().0.then_some(()));
    let mut power = OutputPowerClient::spawn(&socket, "HEADLESS-2");
    power.set(false);
    wait_for("the other output", || is_locked().then_some(()));
}

/// As when another console is in front. A locker is not missed then, nor does
/// one hang that shows nothing.
#[test]
fn without_an_output_no_lock_screen_is_missing() {
    let Some(session) = Session::new() else {
        return;
    };
    let (_compositor, socket) = session.start_with_outputs(0);
    let _locker = SessionLockClient::spawn(&socket).lock_without_covering();
    wait_for("the lock", || {
        (session.lock_screen() == (true, true)).then_some(())
    });
    assert_eq!(session.call::<bool>("IsLocked"), Some(true));
}
