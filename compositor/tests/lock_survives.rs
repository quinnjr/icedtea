//! A locked session stays locked whatever becomes of the compositor, and never
//! without a way out. These are the compositor's rows of the lock table in
//! `docs/superpowers/specs/2026-09-19-de-session-vm-design.md`.

#[path = "support/binary.rs"]
mod binary;

use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use binary::{Killed, bus, command, exit, wait_for};
use icedtea_bus::Connection;
use icedtea_compositor::lock::ContextSocket;
use icedtea_contract::{COMPOSITOR_BUS_NAME, COMPOSITOR_IFACE, COMPOSITOR_PATH, LockScreenState};
use icedtea_harness::{
    CapturedFrame, IdleNotifyClient, OutputChange, OutputManagerClient, OutputPowerClient,
    ScreencopyClient, SessionLockClient, VirtualKeyboardClient, advertised_globals, runtime_dir,
};
use icedtea_registry::Value;

const ABSENT: u8 = LockScreenState::Absent as u8;
const BLANK: u8 = LockScreenState::Blank as u8;
const SHOWN: u8 = LockScreenState::Shown as u8;
const BROKEN: u8 = LockScreenState::Broken as u8;

const KEY_ESC: u32 = 1;
const KEY_BACKSPACE: u32 = 14;
const KEY_LEFTCTRL: u32 = 29;
const KEY_A: u32 = 30;
const KEY_LEFTALT: u32 = 56;
const KEY_F1: u32 = 59;
const KEY_F2: u32 = 60;
const KEY_LEFTMETA: u32 = 125;
const KEY_DELETE: u32 = 111;

/// One login: what outlives a compositor.
struct Session {
    _bus: Killed,
    address: String,
    conn: Connection,
    /// The unit's `RuntimeDirectory=`.
    unit_dir: tempfile::TempDir,
    settings: tempfile::TempDir,
}

impl Session {
    fn new() -> Option<Self> {
        let (bus, address) = bus()?;
        let conn = icedtea_bus::connect(zbus::connection::Builder::address(address.as_str()))
            .expect("connect to the bus");
        let session = Self {
            _bus: bus,
            address,
            conn,
            unit_dir: tempfile::tempdir().expect("tempdir"),
            settings: tempfile::tempdir().expect("tempdir"),
        };
        let schema = icedtea_registry_schema::schema();
        let store = icedtea_registry::store::Store::open(&session.registry(), schema);
        let color = Value::Str("#204060".to_string());
        let path = icedtea_registry_schema::appearance::PALETTE_BACKGROUND;
        store.expect("registry").set(path, &color).expect("set");
        // Found before the wallpapers of a desktop that is installed here, which have no color.
        let pictures = session.settings.path().join("icedtea/wallpapers");
        std::fs::create_dir_all(&pictures).expect("made");
        for mode in ["dark", "light"] {
            let picture = image::RgbImage::from_pixel(8, 8, image::Rgb([0x20, 0x40, 0x60]));
            let file = pictures.join(format!("waves-{mode}.png"));
            picture.save(file).expect("saved");
        }
        Some(session)
    }

    /// The settings: the desktop has a color, for [`desktop_shows`].
    fn registry(&self) -> std::path::PathBuf {
        self.settings.path().join("registry.redb")
    }

    /// Start a compositor, as systemd would after a crash as well, and return it
    /// with the socket it serves.
    fn start(&self) -> (Killed, String) {
        self.start_with_outputs(1)
    }

    fn start_with_outputs(&self, outputs: u32) -> (Killed, String) {
        self.start_with(|compositor| {
            compositor.env("WLR_HEADLESS_OUTPUTS", outputs.to_string());
        })
    }

    fn start_with(&self, set: impl FnOnce(&mut Command)) -> (Killed, String) {
        let mut compositor = command(runtime_dir(), "headless", &self.address);
        compositor.env("ICEDTEA_REGISTRY_DB", self.registry());
        compositor.env("XDG_DATA_HOME", self.settings.path());
        set(&mut compositor);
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
        T: serde::de::DeserializeOwned + zbus::Type,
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

    /// A locker as the session daemon starts it, which may replace another.
    fn locker(&self) -> SessionLockClient {
        let socket: String = self.call("LockerDisplay").expect("a socket");
        SessionLockClient::spawn(&socket)
    }

    /// One that counts at the lock screen as the user's own does: no other program's would.
    fn keyboard(&self) -> VirtualKeyboardClient {
        let socket: String = self.call("LockerDisplay").expect("a socket");
        VirtualKeyboardClient::spawn(&socket)
    }

    /// A locked session is not given to a client that just asks for it.
    fn refuses_a_stranger(&self, socket: &str) {
        let before = self.lock_screen();
        assert!(before.0, "it is locked");
        let stranger = SessionLockClient::spawn(socket).lock_without_covering();
        assert!(stranger.is_finished(), "it was let in");
        assert_eq!(self.lock_screen(), before);
    }

    /// Whether it is locked, and what its lock screen is doing.
    fn lock_screen(&self) -> (bool, u8) {
        self.call("LockScreen").expect("the lock state")
    }

    fn wait_for_lock_screen(&self, state: u8) {
        wait_for("the lock screen's state", || {
            (self.lock_screen() == (true, state)).then_some(())
        });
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

fn locked_by_a_locker(session: &Session) -> SessionLockClient {
    let mut locker = session.locker();
    locker.lock();
    assert!(locker.wait_locked(), "never locked");
    locker
}

fn unlock(session: &Session, mut locker: SessionLockClient) {
    locker.unlock();
    wait_for("the unlock", || {
        (session.lock_screen() == (false, ABSENT)).then_some(())
    });
}

fn press_ctrl_alt_delete(keyboard: &mut VirtualKeyboardClient) {
    press_ctrl_alt(keyboard, KEY_DELETE);
}

/// The keys stay down: there may be nobody left to tell that they are up.
fn log_out(keyboard: &mut VirtualKeyboardClient) {
    keyboard.key_down(KEY_LEFTCTRL);
    keyboard.key_down(KEY_LEFTALT);
    keyboard.key_press(KEY_BACKSPACE);
}

fn press_ctrl_alt(keyboard: &mut VirtualKeyboardClient, key: u32) {
    keyboard.key_down(KEY_LEFTCTRL);
    keyboard.key_down(KEY_LEFTALT);
    keyboard.key_press(key);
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
    assert_eq!(session.lock_screen(), (false, ABSENT));
    assert!(!is_black(&socket), "control: the desktop is not black");
    let locker = locked_by_a_locker(&session);
    assert_eq!(session.lock_screen(), (true, SHOWN));

    session.crash(compositor);
    drop(locker);
    // More than once, and with nobody unlocking in between.
    for _ in 0..3 {
        let (compositor, socket) = session.start();
        assert_eq!(session.lock_screen(), (true, ABSENT));
        assert!(is_black(&socket), "the desktop shows");
        wait_for("the frame", || {
            (session.call("IsLocked") == Some(true)).then_some(())
        });
        session.crash(compositor);
    }

    // A new locker takes over, and can unlock, which is remembered as well.
    let (compositor, socket) = session.start();
    session.refuses_a_stranger(&socket);
    let locker = locked_by_a_locker(&session);
    assert_eq!(session.lock_screen(), (true, SHOWN));
    unlock(&session, locker);
    assert!(!is_black(&socket), "the desktop is back");
    session.crash(compositor);
    let (_compositor, socket) = session.start();
    assert_eq!(session.lock_screen(), (false, ABSENT));
    assert!(!is_black(&socket));
}

/// The moments around it: a lock that is asked for and not on every screen yet
/// counts, and one that was given up does not.
#[test]
fn a_crash_while_locking_leaves_it_locked() {
    let Some(session) = Session::new() else {
        return;
    };
    let (compositor, _socket) = session.start();
    let mut locker = session.locker();
    locker.lock();
    wait_for("the request", || session.lock_screen().0.then_some(()));
    session.crash(compositor);
    let (_compositor, socket) = session.start();
    assert_eq!(session.lock_screen(), (true, ABSENT));
    assert!(is_black(&socket));
}

#[test]
fn a_record_that_is_damaged_means_locked() {
    let Some(session) = Session::new() else {
        return;
    };
    std::fs::write(session.unit_dir.path().join("session-lock"), "?").expect("write");
    let (_compositor, socket) = session.start();
    assert_eq!(session.lock_screen(), (true, ABSENT));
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
    // One of its own: other tests start compositors in the common one.
    let dir = tempfile::tempdir().expect("tempdir");
    for _ in 0..10 {
        let mut compositor = command(dir.path(), "headless", &session.address);
        compositor.env("RUNTIME_DIRECTORY", session.unit_dir.path());
        let compositor = Killed(compositor.spawn().expect("spawn the compositor"));
        let deadline = Instant::now() + Duration::from_secs(20);
        let socket = loop {
            if let Some(name) = sockets(dir.path()).pop() {
                let path = dir.path().join(name);
                if UnixStream::connect(&path).is_ok() {
                    break path.to_string_lossy().into_owned();
                }
            }
            assert!(Instant::now() < deadline, "no socket");
        };
        assert!(is_black(&socket), "the desktop shows");
        let left = std::fs::read_dir(session.unit_dir.path()).expect("the unit's directory");
        let left = left.flatten().map(|entry| entry.file_name());
        let private: Vec<_> = left
            .filter(|name| name != "session-lock" && name != "x11-display")
            .collect();
        assert!(private.is_empty(), "the private socket is still there");
        drop(compositor);
        for suffix in ["", ".lock"] {
            let _ = std::fs::remove_file(format!("{socket}{suffix}"));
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

/// Whether the notice is on the screen, by the color of its text.
fn has_notice(socket: &str) -> bool {
    let frame = ScreencopyClient::spawn(socket).capture();
    let mut pixels = frame.bytes.as_chunks::<4>().0.iter();
    pixels.any(|pixel| pixel[..3] == [0xe0; 3])
}

fn notice_shows(socket: &str) {
    wait_for("the notice", || has_notice(socket).then_some(()));
}

fn notice_is_gone(socket: &str) {
    wait_for("the notice to go", || (!has_notice(socket)).then_some(()));
}

/// Whatever the lock screen is doing, the user gets out. A locker that hangs with
/// its lock screen up looks just like one that works.
#[test]
fn ctrl_alt_delete_always_leads_out() {
    let Some(session) = Session::new() else {
        return;
    };
    let (mut compositor, socket) = session.start();
    let mut keyboard = session.keyboard();
    let mut locker = locked_by_a_locker(&session);
    keyboard.key_press(KEY_A);
    wait_for("the key", || (locker.key_events() > 0).then_some(()));

    assert!(!has_notice(&socket), "control");

    // Esc goes back, and so does any key: what is typed is for the lock screen.
    for key in [KEY_ESC, KEY_A] {
        press_ctrl_alt_delete(&mut keyboard);
        notice_shows(&socket);
        assert_eq!(session.lock_screen(), (true, SHOWN), "it is as it was");
        let before = locker.key_events();
        keyboard.key_press(key);
        notice_is_gone(&socket);
        wait_for("the key", || (locker.key_events() > before).then_some(()));
    }
    // One press of anything loses nothing.
    press_ctrl_alt(&mut keyboard, KEY_BACKSPACE);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(session.lock_screen(), (true, SHOWN));

    // The second press has it replaced, which takes the notice away.
    press_ctrl_alt_delete(&mut keyboard);
    press_ctrl_alt_delete(&mut keyboard);
    session.wait_for_lock_screen(BROKEN);
    notice_shows(&socket);
    drop(locker);
    session.wait_for_lock_screen(ABSENT);
    let locker = locked_by_a_locker(&session);
    assert_eq!(session.lock_screen(), (true, SHOWN));
    notice_is_gone(&socket);

    press_ctrl_alt_delete(&mut keyboard);
    log_out(&mut keyboard);
    assert_eq!(exit(&mut compositor).code(), Some(0), "logged out");
    drop(locker);
}

/// A crashed locker leaves the screen black. If no other comes, it says so.
#[test]
fn without_a_lock_screen_the_user_is_told_and_can_log_out() {
    let Some(session) = Session::new() else {
        return;
    };
    let (mut compositor, socket) = session.start();
    let mut keyboard = session.keyboard();
    drop(locked_by_a_locker(&session));
    session.wait_for_lock_screen(ABSENT);
    assert!(is_black(&socket), "too early to complain");
    notice_shows(&socket);

    // A locker that comes after all takes it away.
    let locker = locked_by_a_locker(&session);
    notice_is_gone(&socket);
    drop(locker);
    session.wait_for_lock_screen(ABSENT);
    assert!(is_black(&socket), "the old notice is gone");
    notice_shows(&socket);
    press_ctrl_alt(&mut keyboard, KEY_BACKSPACE);
    press_ctrl_alt_delete(&mut keyboard);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(session.lock_screen(), (true, ABSENT), "still there");
    log_out(&mut keyboard);
    assert_eq!(exit(&mut compositor).code(), Some(0), "logged out");
}

#[test]
fn another_lock_surface_gets_the_keys_when_the_first_goes() {
    let Some(session) = Session::new() else {
        return;
    };
    let (_compositor, _socket) = session.start_with_outputs(2);
    let mut keyboard = session.keyboard();
    let mut locker = locked_by_a_locker(&session);
    locker.uncover_first();
    assert_eq!(session.lock_screen(), (true, SHOWN));
    let before = locker.key_events();
    keyboard.key_press(KEY_A);
    wait_for("the key", || (locker.key_events() > before).then_some(()));
}

/// Also one that covers only a part, or one output while another is off.
#[test]
fn a_locker_is_told_of_its_lock_whatever_it_covers() {
    let Some(session) = Session::new() else {
        return;
    };
    let (_compositor, socket) = session.start_with_outputs(2);
    for is_off in [false, true] {
        if is_off {
            OutputManagerClient::apply(&socket, "HEADLESS-1", OutputChange::Disable);
        }
        let mut locker = session.locker().lock_without_covering();
        locker.cover_one();
        std::thread::sleep(Duration::from_secs(5));
        assert_eq!(session.lock_screen(), (true, SHOWN));
        // To unlock before one is told is an error.
        unlock(&session, locker);
    }
}

/// Whoever may take over a lock may also unlock it.
#[test]
fn a_dead_locker_is_not_replaced_by_just_anyone() {
    let Some(session) = Session::new() else {
        return;
    };
    let (_compositor, socket) = session.start();
    let mut first = SessionLockClient::spawn(&socket);
    first.lock();
    assert!(first.wait_locked(), "anyone may lock what is not locked");
    drop(first);
    session.wait_for_lock_screen(ABSENT);
    session.refuses_a_stranger(&socket);
    let locker = locked_by_a_locker(&session);
    session.refuses_a_stranger(&socket);
    unlock(&session, locker);

    // Somebody tidied up the runtime directory.
    let path = session.call::<String>("LockerDisplay").expect("a socket");
    std::fs::remove_file(&path).expect("remove");
    let locker = locked_by_a_locker(&session);
    unlock(&session, locker);
}

/// The session daemon starts another then. It does not ask by itself.
// Mutation checks: don't tell; tell at once.
#[test]
fn a_lock_screen_that_goes_is_told_of_unless_another_comes_at_once() {
    let Some(session) = Session::new() else {
        return;
    };
    let (_compositor, _) = session.start();
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(COMPOSITOR_IFACE)
        .member("SessionLockChanged")
        .build()
        .expect("a rule");
    let signals = icedtea_bus::MessageIterator::for_match_rule(rule, &session.conn, None);
    let signals = signals.expect("subscribe");
    let (tell, told) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for signal in signals.flatten() {
            let (_, is_locked) = signal.body().deserialize::<(u64, bool)>().expect("a lock");
            if tell.send(is_locked).is_err() {
                return;
            }
        }
    });
    let long = Duration::from_secs(10);
    let first = locked_by_a_locker(&session);
    assert_eq!(told.recv_timeout(long), Ok(true), "the lock");
    let is_gone = Instant::now();
    drop(first);
    assert_eq!(told.recv_timeout(long), Ok(true), "it is gone");
    let took = is_gone.elapsed();
    assert!(took >= Duration::from_millis(900), "{took:?}");
    assert!(took < Duration::from_secs(4), "{took:?}");
    assert_eq!(session.lock_screen(), (true, ABSENT));
    unlock(&session, locked_by_a_locker(&session));
}

/// `until swaylock; do sleep 1; done` outlives the compositor, and the session daemon
/// starts no other as long as it runs.
#[test]
fn a_locker_that_keeps_trying_gets_in_after_a_crash() {
    let Some(session) = Session::new() else {
        return;
    };
    // One of its own: in the common one, the compositor of another test may take the name.
    let dir = tempfile::tempdir().expect("tempdir");
    let start = || {
        session.start_with(|compositor| {
            compositor.env("XDG_RUNTIME_DIR", dir.path());
        })
    };
    let (compositor, _socket) = start();
    let path = session.call::<String>("LockerDisplay").expect("a socket");
    drop(locked_by_a_locker(&session));
    session.crash(compositor);
    assert!(UnixStream::connect(&path).is_err(), "control");
    let (_compositor, _socket) = start();
    wait_for("the socket", || UnixStream::connect(&path).ok());
    let mut locker = SessionLockClient::spawn(&path);
    locker.lock();
    assert!(locker.wait_locked(), "never locked");
    unlock(&session, locker);
}

#[test]
fn the_compositor_stops_listening_when_a_context_is_closed() {
    let Some(session) = Session::new() else {
        return;
    };
    let (_compositor, socket) = session.start();
    let common = runtime_dir().join(&socket);
    let path = runtime_dir().join(format!("{socket}-closed"));
    let context =
        ContextSocket::open(&common, path.clone(), "org.flatpak", "1").expect("a sandbox");
    // Closing it removes the file, which alone would keep others out.
    let kept = runtime_dir().join(format!("{socket}-kept"));
    std::fs::rename(path, &kept).expect("rename");
    assert!(UnixStream::connect(&kept).is_ok(), "control");
    drop(context);
    wait_for("the end of it", || UnixStream::connect(&kept).err());
}

/// An app in a sandbox could show a password prompt of its own, or unlock once the
/// user has gone. So it is not offered the lock, whatever engine it names, before, while and
/// after it is locked. That nobody can bind what they are not offered is libwayland's part.
#[test]
fn a_sandboxed_app_is_not_offered_the_lock() {
    let Some(session) = Session::new() else {
        return;
    };
    let (_compositor, socket) = session.start();
    let common = runtime_dir().join(&socket);
    let sandbox = |engine: &str, name: &str| {
        let path = runtime_dir().join(format!("{socket}-{name}"));
        ContextSocket::open(&common, path, engine, "1").expect("a sandbox")
    };
    let sandboxes = [
        sandbox("org.flatpak", "flatpak"),
        sandbox("org.icedtea.Compositor", "claims"),
    ];
    let is_refused = |sandbox: &ContextSocket| {
        let path = sandbox.path().to_str().expect("text");
        let offered = advertised_globals(path);
        !offered.iter().any(|it| it == "ext_session_lock_manager_v1")
    };
    for sandbox in &sandboxes {
        assert!(is_refused(sandbox));
        assert_eq!(session.lock_screen(), (false, ABSENT));

        // It is not to get out of there by a context of its own.
        let inner = runtime_dir().join(format!("{socket}-inner"));
        let nested = ContextSocket::open(sandbox.path(), inner, "org.flatpak", "2");
        assert!(nested.is_err());

        // Any app is to work in it.
        let path = sandbox.path().to_str().expect("text");
        let app = icedtea_harness::TestClient::map_toplevel(path, "sandboxed", "sandboxed");
        drop(app);
    }

    let locker = locked_by_a_locker(&session);
    assert!(sandboxes.iter().all(is_refused));
    drop(locker);
    session.wait_for_lock_screen(ABSENT);
    assert!(sandboxes.iter().all(is_refused));
    assert_eq!(session.lock_screen(), (true, ABSENT));
    let locker = locked_by_a_locker(&session);
    unlock(&session, locker);
}

/// Whichever has it.
#[test]
fn the_keyboard_moves_on_when_an_output_is_powered_off() {
    let Some(session) = Session::new() else {
        return;
    };
    let (_compositor, socket) = session.start_with_outputs(2);
    let mut keyboard = session.keyboard();
    let mut locker = locked_by_a_locker(&session);
    for name in ["HEADLESS-1", "HEADLESS-2"] {
        let mut power = OutputPowerClient::spawn(&socket, name);
        power.set(false);
        let before = locker.key_events();
        keyboard.key_press(KEY_A);
        wait_for("the key", || (locker.key_events() > before).then_some(()));
        power.set(true);
    }
    unlock(&session, locker);
}

/// Volume, brightness and sleep are for whoever is there. All else is not.
#[test]
fn only_safe_key_bindings_work_while_locked() {
    let Some(session) = Session::new() else {
        return;
    };
    let tools = session.unit_dir.path().join("bin");
    std::fs::create_dir(&tools).expect("mkdir");
    let ran = tools.join("ran");
    for tool in ["wpctl", "foot"] {
        let script = format!("#!/bin/sh\necho {tool} >> {}\n", ran.display());
        std::fs::write(tools.join(tool), script).expect("write");
        let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(tools.join(tool), executable).expect("chmod");
    }
    let registry = session.registry();
    let schema = icedtea_registry_schema::schema();
    let store = icedtea_registry::store::Store::open(&registry, schema).expect("registry");
    for (action, key) in [
        ("spawn:wpctl set-mute @DEFAULT_AUDIO_SINK@ toggle", "KEY_F1"),
        ("spawn:foot", "KEY_F2"),
    ] {
        let combo = icedtea_registry_schema::keybindings::KeyCombo {
            modifiers: vec!["SUPER".to_string()],
            key: key.to_string(),
        };
        let path = icedtea_registry_schema::keybindings::path_for(action);
        let combo = Value::Record(combo.record());
        store.set(&path, &combo).expect("set");
    }
    drop(store);
    let path = format!(
        "{}:{}",
        tools.display(),
        std::env::var("PATH").expect("PATH")
    );
    let (compositor, _socket) = session.start_with(|compositor| {
        compositor
            .env("ICEDTEA_REGISTRY_DB", &registry)
            .env("PATH", &path);
    });
    let mut keyboard = session.keyboard();
    let mut press = |key| {
        keyboard.key_down(KEY_LEFTMETA);
        keyboard.key_press(key);
        keyboard.key_up(KEY_LEFTMETA);
        keyboard.pump();
    };
    let ran = || std::fs::read_to_string(&ran).unwrap_or_default();
    press(KEY_F2);
    wait_for("the control", || (ran() == "foot\n").then_some(()));
    let _locker = locked_by_a_locker(&session);
    press(KEY_F2);
    press(KEY_F1);
    wait_for("the volume", || (ran() == "foot\nwpctl\n").then_some(()));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(ran(), "foot\nwpctl\n");
    let pid = compositor.0.id();
    let children = std::process::Command::new("ps")
        .args(["-o", "stat=,args=", "--ppid", &pid.to_string()])
        .output()
        .expect("ps");
    let children = String::from_utf8_lossy(&children.stdout).into_owned();
    assert!(!children.contains("defunct"), "{children}");
}

/// Without a record, a crash would unlock.
#[test]
fn it_does_not_start_where_it_cannot_record_the_lock() {
    let Some(session) = Session::new() else {
        return;
    };
    std::fs::create_dir(session.unit_dir.path().join("session-lock")).expect("mkdir");
    let mut compositor = command(runtime_dir(), "headless", &session.address);
    compositor.env("RUNTIME_DIRECTORY", session.unit_dir.path());
    let mut compositor = Killed(compositor.spawn().expect("spawn"));
    assert_ne!(exit(&mut compositor).code(), Some(0));
}

/// Whether an output shows any of the desktop, which has a color
/// ([`Session::registry`]). The notice and the lock screen of these tests have none.
fn desktop_shows(socket: &str) -> Vec<bool> {
    let frames = ScreencopyClient::spawn(socket).capture_all();
    frames.iter().map(is_coloured).collect()
}

fn is_coloured(frame: &CapturedFrame) -> bool {
    let mut pixels = frame.bytes.as_chunks::<4>().0.iter();
    pixels.any(|pixel| pixel[0] != pixel[1] || pixel[1] != pixel[2])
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
    let locker = locked_by_a_locker(&session);
    for (name, change) in CHANGES {
        OutputManagerClient::apply(&socket, name, change);
        let shows = desktop_shows(&socket);
        assert!(!shows.contains(&true), "{name} {change:?}: {shows:?}");
    }
    assert_eq!(session.lock_screen(), (true, SHOWN));
    drop(locker);
    // A new locker, that is there for both.
    let locker = locked_by_a_locker(&session);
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
    drop(locked_by_a_locker(&session));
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

/// Nor is it lit for it.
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
        let locker = locked_by_a_locker(&session);
        as_before("locked");
        unlock(&session, locker);
        as_before("unlocked");
    }

    // One that is gone, or gives up, before it gets that far.
    let mut locker = session.locker();
    locker.lock();
    drop(locker);
    as_before("after a crash");
    let idler = session.locker().lock_without_covering();
    session.wait_for_lock_screen(BLANK);
    assert!(!desktop_shows(&socket).contains(&true));
    assert_eq!(OutputManagerClient::outputs(&socket), before, "unannounced");
    as_before("after waiting for long enough");
    drop(idler);

    // Switched on by the user while locked, it stays on.
    let locker = locked_by_a_locker(&session);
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
    let locker = locked_by_a_locker(&session);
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
    // It has just had one, and gets none for a second. Later it is given one at once,
    // which a headless output presents at once.
    {
        let mut locker = session.locker();
        locker.lock();
        wait_for("the request", || session.lock_screen().0.then_some(()));
        assert!(!is_locked(), "the slow output had no frame yet");
        wait_for("the frame", || is_locked().then_some(()));
        assert!(locker.wait_locked(), "never locked");
        // There is no desktop to hide for the next one.
        drop(locker);
        wait_for("the locker to be missed", || {
            (session.lock_screen() == (true, ABSENT)).then_some(())
        });
        let locker = locked_by_a_locker(&session);
        assert!(is_locked());
        unlock(&session, locker);
        assert!(!is_locked());
    }

    // An output that is gone shows nothing.
    let mut locker = session.locker();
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
    let (_compositor, _socket) = session.start_with_outputs(0);
    let _locker = session.locker().lock_without_covering();
    wait_for("the lock", || {
        (session.lock_screen() == (true, SHOWN)).then_some(())
    });
    assert_eq!(session.call::<bool>("IsLocked"), Some(true));
}

/// An idle tool switches on every output that it knows. One that the user
/// disabled stays off, but for the user: also if it was so from the start, and
/// though they name no mode.
#[test]
fn an_output_that_the_user_disabled_is_not_powered_on() {
    let Some(session) = Session::new() else {
        return;
    };
    let registry = session.registry();
    let disabled = icedtea_registry_schema::displays::DisplayConfig {
        name: "HEADLESS-1".to_string(),
        enabled: false,
        width: 0,
        height: 0,
        refresh_mhz: 0,
        place: Some((0, 0)),
        scale: 2.0,
        transform: 0,
    };
    let schema = icedtea_registry_schema::schema();
    let store = icedtea_registry::store::Store::open(&registry, schema).expect("registry");
    for (path, value) in disabled.entries() {
        store.set(&path, &value).expect("set");
    }
    drop(store);
    let (_compositor, socket) = session.start_with(|compositor| {
        compositor
            .env("ICEDTEA_REGISTRY_DB", &registry)
            .env("WLR_HEADLESS_OUTPUTS", "2");
    });
    let first = || {
        let outputs = OutputManagerClient::outputs(&socket);
        let found = outputs
            .into_iter()
            .find(|output| output.name == "HEADLESS-1");
        found.expect("it is known")
    };
    assert!(!first().enabled, "control");
    OutputManagerClient::apply(&socket, "HEADLESS-1", OutputChange::Enable);
    let mut power = OutputPowerClient::spawn(&socket, "HEADLESS-1");
    OutputManagerClient::apply(&socket, "HEADLESS-1", OutputChange::Disable);
    power.ask(true);
    assert!(!first().enabled, "by a power request");
    // There is one per output.
    drop(power);
    OutputManagerClient::apply(&socket, "HEADLESS-1", OutputChange::Enable);
    assert!(first().enabled, "by the user");
    // From here on it is powered off and on, with all that it had.
    OutputManagerClient::apply(&socket, "HEADLESS-1", OutputChange::Scale(1.5));
    let before = first();
    let mut power = OutputPowerClient::spawn(&socket, "HEADLESS-1");
    for _ in 0..2 {
        power.set(false);
        assert!(!first().enabled);
        power.set(true);
        assert_eq!(first(), before);
    }
}

/// One client knows the output from when it was on, and one does not. wlroots before 0.20.3 ends
/// the compositor when it is switched on again.
// Mutation check: run it with wlroots 0.20.0.
#[test]
fn an_output_is_switched_on_before_clients_that_came_before_and_after_it_was_off() {
    let Some(session) = Session::new() else {
        return;
    };
    let (_compositor, socket) = session.start_with_outputs(2);
    let _before = OutputManagerClient::stay(&socket);
    OutputManagerClient::apply(&socket, "HEADLESS-1", OutputChange::Disable);
    let _after = OutputManagerClient::stay(&socket);
    OutputManagerClient::apply(&socket, "HEADLESS-1", OutputChange::Enable);
    assert_eq!(enabled(&socket), ["HEADLESS-1", "HEADLESS-2"]);
}

/// A login with these outputs saved as disabled.
fn login_with_disabled<'a>(
    session: &Session,
    outputs: u32,
    names: impl IntoIterator<Item = &'a str>,
) -> (Killed, String) {
    let registry = session.registry();
    let schema = icedtea_registry_schema::schema();
    let store = icedtea_registry::store::Store::open(&registry, schema).expect("registry");
    for name in names {
        let disabled = icedtea_registry_schema::displays::DisplayConfig {
            name: name.to_string(),
            enabled: false,
            width: 0,
            height: 0,
            refresh_mhz: 0,
            place: Some((0, 0)),
            scale: 2.0,
            transform: 0,
        };
        for (path, value) in disabled.entries() {
            store.set(&path, &value).expect("set");
        }
    }
    drop(store);
    session.start_with(|compositor| {
        compositor
            .env("ICEDTEA_REGISTRY_DB", &registry)
            .env("WLR_HEADLESS_OUTPUTS", outputs.to_string());
    })
}

fn enabled(socket: &str) -> Vec<String> {
    let mut on: Vec<String> = OutputManagerClient::outputs(socket)
        .into_iter()
        .filter(|output| output.enabled)
        .map(|output| output.name)
        .collect();
    on.sort();
    on
}

/// Whichever is announced first.
#[test]
fn an_output_that_the_user_disabled_is_off_after_the_login() {
    for (disabled, on) in [
        ("HEADLESS-1", "HEADLESS-2"),
        ("HEADLESS-2", "HEADLESS-1"),
        // Nobody could enable any without one.
        ("HEADLESS-1 HEADLESS-2", "HEADLESS-1"),
    ] {
        let Some(session) = Session::new() else {
            return;
        };
        let (_compositor, socket) = login_with_disabled(&session, 2, disabled.split(' '));
        assert_eq!(enabled(&socket), [on], "{disabled} disabled");
        assert_eq!(desktop_shows(&socket), [true]);
    }
}

/// One that was never lit has been told no place. If it is enabled and nothing is said of one,
/// it goes where it was saved to be, not to 0,0 over the other.
// Mutation check: do not have `tell_outputs` place one that is off, and take the place in each
// head for one that a client asks for.
#[test]
fn an_output_that_is_enabled_after_the_login_goes_where_it_was() {
    let Some(session) = Session::new() else {
        return;
    };
    let registry = session.registry();
    let schema = icedtea_registry_schema::schema();
    let store = icedtea_registry::store::Store::open(&registry, schema).expect("registry");
    for (name, enabled, y) in [("HEADLESS-1", false, 720), ("HEADLESS-2", true, 0)] {
        let saved = icedtea_registry_schema::displays::DisplayConfig {
            name: name.to_string(),
            enabled,
            width: 1280,
            height: 720,
            refresh_mhz: 0,
            place: Some((0, y)),
            scale: 1.0,
            transform: 0,
        };
        for (path, value) in saved.entries() {
            store.set(&path, &value).expect("set");
        }
    }
    drop(store);
    let (_compositor, socket) = login_with_disabled(&session, 2, []);
    assert_eq!(enabled(&socket), ["HEADLESS-2"]);
    OutputManagerClient::apply(&socket, "HEADLESS-1", OutputChange::Enable);
    let outputs = OutputManagerClient::outputs(&socket);
    let mut places: Vec<_> = outputs.into_iter().map(|o| (o.name, o.position)).collect();
    places.sort();
    let expected = [("HEADLESS-1", (0, 720)), ("HEADLESS-2", (0, 0))];
    assert_eq!(places, expected.map(|(name, at)| (name.to_owned(), at)));
}

/// Also if it was powered off when they disabled it, and not if it was only
/// powered off while they changed another.
#[test]
fn an_output_that_is_disabled_while_it_is_powered_off_stays_off() {
    let Some(session) = Session::new() else {
        return;
    };
    let (compositor, socket) = login_with_disabled(&session, 2, []);
    let first = || {
        let outputs = OutputManagerClient::outputs(&socket);
        let mut outputs = outputs.into_iter();
        outputs
            .find(|output| output.name == "HEADLESS-1")
            .expect("it is known")
    };
    OutputManagerClient::apply(&socket, "HEADLESS-1", OutputChange::Scale(1.5));
    OutputManagerClient::apply(&socket, "HEADLESS-1", OutputChange::Move(3000, 500));
    let before = first();
    let mut power = OutputPowerClient::spawn(&socket, "HEADLESS-1");
    power.set(false);
    for change in [
        OutputChange::Scale(2.0),
        OutputChange::Move(50, 0),
        OutputChange::Resize(1000, 700),
    ] {
        OutputManagerClient::apply(&socket, "HEADLESS-2", change);
    }
    power.set(true);
    let after = first();
    assert_eq!(
        (after.enabled, after.scale),
        (true, before.scale),
        "it was not meant"
    );
    // On the right of the other one still, which is smaller now.
    assert_eq!((before.position, after.position.0), ((1280, 500), 500));

    power.set(false);
    OutputManagerClient::apply(&socket, "HEADLESS-1", OutputChange::Disable);
    power.ask(true);
    assert_eq!(enabled(&socket), ["HEADLESS-2"], "by a power request");
    drop(power);
    // The settings are saved on another thread.
    let registry = session.registry();
    std::thread::sleep(Duration::from_secs(1));
    session.crash(compositor);
    let schema = icedtea_registry_schema::schema();
    let store = icedtea_registry::store::Store::open(&registry, schema).expect("registry");
    let saved = icedtea_registry_schema::displays::DisplayConfig::load_all(
        &icedtea_registry::Registry::direct(std::sync::Arc::new(std::sync::Mutex::new(store))),
    )
    .expect("the settings");
    let saved = saved.into_iter().find(|d| d.name == "HEADLESS-1");
    let saved = saved.expect("it is saved");
    assert_eq!((saved.enabled, saved.scale), (false, 1.5));
    assert_eq!(saved.place, Some(after.position));
    assert!(saved.width > 0, "its mode is kept");
    let (_compositor, socket) = login_with_disabled(&session, 2, []);
    assert_eq!(enabled(&socket), ["HEADLESS-2"], "after the next login");
}

/// Also if another did not take all that is saved for it, and so never is as saved.
/// What changes neither the size nor the place of another is a change too.
#[test]
fn an_output_that_is_not_as_saved_does_not_undo_what_is_said_of_another() {
    let Some(session) = Session::new() else {
        return;
    };
    let registry = session.registry();
    let schema = icedtea_registry_schema::schema();
    let store = icedtea_registry::store::Store::open(&registry, schema).expect("registry");
    let saved = icedtea_registry_schema::displays::DisplayConfig {
        name: "HEADLESS-2".to_string(),
        enabled: true,
        width: 1280,
        height: 720,
        refresh_mhz: 60_000,
        place: Some((1280, 0)),
        scale: 1.0,
        // There is none such.
        transform: 99,
    };
    for (path, value) in saved.entries() {
        store.set(&path, &value).expect("set");
    }
    drop(store);
    let (_compositor, socket) = login_with_disabled(&session, 2, []);
    let mut power = OutputPowerClient::spawn(&socket, "HEADLESS-1");
    power.set(false);
    OutputManagerClient::apply(&socket, "HEADLESS-1", OutputChange::Disable);
    power.ask(true);
    assert_eq!(enabled(&socket), ["HEADLESS-2"], "it was meant");

    OutputManagerClient::apply(&socket, "HEADLESS-1", OutputChange::Enable);
    for change in [OutputChange::TurnAround, OutputChange::Slow] {
        power.set(false);
        OutputManagerClient::apply(&socket, "HEADLESS-2", change);
        power.set(true);
        assert_eq!(enabled(&socket), ["HEADLESS-1", "HEADLESS-2"], "not meant");
    }
}

/// The registry may come after the compositor. Until then the outputs are as they
/// come, and what the user changes about them must neither replace what is saved nor
/// be undone.
#[test]
fn displays_that_are_read_late_are_applied_and_not_overwritten() {
    use icedtea_registry_schema::displays::DisplayConfig;
    let Some(session) = Session::new() else {
        return;
    };
    let display = |name: &str, enabled, scale, x| DisplayConfig {
        name: name.to_string(),
        enabled,
        width: 1000,
        height: 700,
        refresh_mhz: 0,
        place: Some((x, 0)),
        scale,
        transform: 0,
    };
    let undocked = display("DP-9", true, 2.0, 0);
    let store = icedtea_registry::store::Store::open(
        &session.unit_dir.path().join("registry.redb"),
        icedtea_registry_schema::schema(),
    )
    .expect("registry");
    let store = std::sync::Arc::new(std::sync::Mutex::new(store));
    let registry = icedtea_registry::Registry::direct(std::sync::Arc::clone(&store));
    let saved = [
        display("HEADLESS-1", true, 2.0, 0),
        display("HEADLESS-2", false, 2.0, 3000),
        display("HEADLESS-3", true, 1.25, 5000),
        display("HEADLESS-4", true, 1.5, 7000),
        display("HEADLESS-6", true, 1.5, 9000),
        display("HEADLESS-7", true, 1.5, 11000),
        undocked.clone(),
    ];
    DisplayConfig::save_all(&registry, &saved).expect("save");

    let (_compositor, socket) = session.start_with(|compositor| {
        compositor
            .env_remove("ICEDTEA_REGISTRY_DB")
            .env("WLR_HEADLESS_OUTPUTS", "7");
    });
    let find = |name: &str| {
        let outputs = OutputManagerClient::outputs(&socket).into_iter();
        let mut found = outputs.filter(|output| output.name == name);
        found.next().expect("it is known")
    };
    assert_eq!(enabled(&socket).len(), 7, "control");
    OutputManagerClient::apply(&socket, "HEADLESS-7", OutputChange::TurnAround);
    OutputManagerClient::apply(&socket, "HEADLESS-6", OutputChange::Disable);
    OutputManagerClient::apply(&socket, "HEADLESS-1", OutputChange::Scale(3.0));
    let mut power = OutputPowerClient::spawn(&socket, "HEADLESS-4");
    power.set(false);
    std::thread::sleep(Duration::from_secs(1));
    let read = || DisplayConfig::load_all(&registry).expect("the settings");
    assert_eq!(read().len(), saved.len());

    // SAFETY: nothing else in this test reads or writes the environment now.
    unsafe { std::env::set_var("DBUS_SESSION_BUS_ADDRESS", &session.address) };
    let serve = |store| {
        let (changes_tx, changes_rx) = crossbeam_channel::unbounded();
        icedtea_registry::service::spawn(store, changes_rx, changes_tx).expect("serve it")
    };
    // One that is there, and goes away again without having told any setting.
    let first = icedtea_bus::connect(
        zbus::connection::Builder::address(session.address.as_str())
            .name(icedtea_registry::REGISTRY_BUS_NAME),
    )
    .expect("take its name");
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(enabled(&socket).len(), 5, "control");
    first.close().expect("close");
    let _registry = serve(store);
    wait_for("the displays to be applied", || {
        (enabled(&socket) == ["HEADLESS-1", "HEADLESS-3", "HEADLESS-5", "HEADLESS-7"]).then_some(())
    });
    assert_eq!(find("HEADLESS-1").scale, 3.0, "the user changed that");
    assert_eq!(find("HEADLESS-7").scale, 1.0, "and that");
    // In the order in which they are saved, without the gaps.
    let third = find("HEADLESS-3");
    assert_eq!((third.scale, third.position), (1.25, (426, 0)));
    let seventh = find("HEADLESS-7").position;
    assert_eq!(seventh, (426 + 800, 0));
    power.set(true);
    let fourth = find("HEADLESS-4");
    assert_eq!((fourth.scale, fourth.position), (1.5, seventh));
    assert!(find("HEADLESS-7").position.0 > seventh.0);

    // And what was changed is saved, without what is not connected going.
    let now = wait_for("the change to be saved", || {
        let now = read();
        now.iter()
            .any(|d| d.name == "HEADLESS-1" && d.scale == 3.0)
            .then_some(now)
    });
    // HEADLESS-5 was not saved. But how they are to each other is saved of all.
    assert_eq!(now.len(), saved.len() + 1, "{now:?}");
    let turned = now.iter().find(|d| d.name == "HEADLESS-7");
    assert_eq!(turned.expect("it is saved").transform, 2);
    for display in &saved[1..] {
        if display.name == "HEADLESS-7" {
            continue;
        }
        let expected = DisplayConfig {
            enabled: display.enabled && display.name != "HEADLESS-6",
            ..display.clone()
        };
        let is_it = |now: &DisplayConfig| {
            let place = expected.place;
            DisplayConfig {
                place,
                ..now.clone()
            } == expected
        };
        assert!(now.iter().any(is_it), "{expected:?} is not in {now:?}");
    }
    // Where they are is saved as they are now: in the same order, without the gaps.
    let x = |name: &str| now.iter().find(|d| d.name == name).expect("saved").place;
    let in_order = saved.iter().filter(|d| d.name != undocked.name);
    let in_order: Vec<_> = in_order.map(|d| x(&d.name)).collect();
    assert!(in_order.is_sorted_by(|a, b| a < b), "{now:?}");
    assert_eq!(in_order[0], Some((0, 0)));
    OutputManagerClient::apply(&socket, "HEADLESS-5", OutputChange::Scale(1.75));
    let now = wait_for("the next change to be saved", || {
        let now = read();
        now.iter()
            .any(|d| d.name == "HEADLESS-5" && d.scale == 1.75)
            .then_some(now)
    });
    // It is somewhere else to the others at most, as it was saved to be over one.
    let is_it = |saved: &DisplayConfig| {
        let place = undocked.place;
        undocked
            == DisplayConfig {
                place,
                ..saved.clone()
            }
    };
    assert!(now.iter().any(is_it), "{now:?}");
}

/// Whoever changes a setting, the compositor goes by it, and by the last of many. It needs no
/// call from the settings app.
// Mutation check: do not follow it.
#[test]
fn a_setting_that_is_changed_elsewhere_is_followed() {
    use icedtea_registry::{Registry, Value};
    use icedtea_registry_schema::workspaces::NAMES;
    let Some(session) = Session::new() else {
        return;
    };
    let store = icedtea_registry::Store::in_memory(icedtea_registry_schema::schema());
    let store = std::sync::Arc::new(std::sync::Mutex::new(store.expect("a store")));
    // SAFETY: nothing else in this test reads or writes the environment now.
    unsafe { std::env::set_var("DBUS_SESSION_BUS_ADDRESS", &session.address) };
    let (changes_tx, changes_rx) = crossbeam_channel::unbounded();
    let _served = icedtea_registry::service::spawn(store, changes_rx, changes_tx).expect("serve");
    let (_compositor, _socket) = session.start_with(|compositor| {
        compositor.env_remove("ICEDTEA_REGISTRY_DB");
    });
    let names = || {
        let state: icedtea_contract::Snapshot = session.call("GetState").expect("the state");
        let names = state.workspaces.into_iter().map(|workspace| workspace.name);
        names.collect::<Vec<_>>()
    };
    let registry = Registry::connect().expect("the registry");
    for round in 0..5 {
        let last = vec![format!("{round}"), "last".to_string()];
        for i in 0..20 {
            let value = Value::StrList(vec![format!("{round}.{i}")]);
            registry.set(NAMES, &value).expect("set");
        }
        registry
            .set(NAMES, &Value::StrList(last.clone()))
            .expect("set");
        wait_for("the last names", || (names() == last).then_some(()));
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(names(), last, "an older one came later");
    }
}

/// `wlr` does as the client says, which would leave nothing to undo it on.
#[test]
fn the_last_output_is_not_disabled() {
    let Some(session) = Session::new() else {
        return;
    };
    let (_compositor, socket) = session.start();
    OutputManagerClient::apply(&socket, "HEADLESS-1", OutputChange::Disable);
    assert_eq!(enabled(&socket), ["HEADLESS-1"]);
    assert_eq!(desktop_shows(&socket), [true]);
}

/// logind, as far as whoever holds up sleep needs it.
struct Logind {
    held: Held,
    /// Who asked.
    holder: Holder,
}

#[zbus::interface(name = "org.freedesktop.login1.Manager")]
impl Logind {
    #[zbus(name = "Inhibit")]
    fn inhibit(
        &self,
        what: &str,
        _who: &str,
        _why: &str,
        mode: &str,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::OwnedFd {
        *self.holder.lock().expect("holder") = header.sender().expect("sender").to_string();
        assert_eq!((what, mode), ("sleep", "delay"));
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().expect("pair");
        self.held.lock().expect("held").push(ours);
        std::os::fd::OwnedFd::from(theirs).into()
    }
}

/// The session daemon is down, or its locker is slow, when the machine is to
/// sleep. The compositor holds it up and locks, and lets another locker take over.
#[test]
fn the_machine_does_not_sleep_unlocked_without_the_session_daemon() {
    sleep_without_the_session_daemon(true);
}

/// Nor when nobody can say whether there is a locker, as the registry is down.
#[test]
fn the_machine_does_not_sleep_unlocked_without_the_settings() {
    sleep_without_the_session_daemon(false);
}

/// An unlock can come after the session was found to be locked and before the machine is
/// off. It would wake up with the desktop open to anyone.
#[test]
fn nobody_unlocks_a_machine_that_is_about_to_sleep() {
    let Some(session) = Session::new() else {
        return;
    };
    let (system, held, _) = serve_logind(&session);
    set_locker(&session, &Value::Str("true".to_string()));
    let (_compositor, socket) = session.start();
    wait_for("the hold", || is_held(&held).filter(|is| *is));
    let mut locker = locked_by_a_locker(&session);
    prepare_for_sleep(&system, true);
    wait_for("the release", || is_held(&held).filter(|is| !is));

    let mut camera = ScreencopyClient::spawn(&socket);
    locker.unlock();
    let mut seen = Vec::new();
    wait_for("the compositor's own lock", || {
        seen.extend(camera.capture_all());
        let screen = session.lock_screen();
        assert!(screen.0, "it was open");
        let is_told = session.call("IsLocked") == Some(true);
        (screen == (true, ABSENT) && is_told).then_some(())
    });
    seen.extend(camera.capture_all());
    assert!(
        !seen.iter().any(is_coloured),
        "the desktop was on the screen"
    );
    session.refuses_a_stranger(&socket);

    // The locker that is started for that one, which is there before the machine sleeps.
    let locker = locked_by_a_locker(&session);
    prepare_for_sleep(&system, false);
    wait_for("the hold, again", || is_held(&held).filter(|is| *is));
    unlock(&session, locker);
    assert_eq!(desktop_shows(&socket), [true]);
}

/// The deliberate way to type at the lock screen from another computer: what is started with
/// the lockers' socket is offered all that any program is, though that has a security context
/// as a sandbox has, and its keys count.
#[test]
fn whoever_has_the_socket_for_lockers_types_at_the_lock_screen() {
    let Some(session) = Session::new() else {
        return;
    };
    let (_compositor, socket) = session.start();
    let mut locker = locked_by_a_locker(&session);
    let theirs: String = session.call("LockerDisplay").expect("a socket");
    let sorted = |socket: &str| {
        let mut globals = advertised_globals(socket);
        globals.sort_unstable();
        globals
    };
    assert_eq!(sorted(&theirs), sorted(&socket));
    let mut keyboard = VirtualKeyboardClient::spawn(&theirs);
    // The first keyboard of the seat: the locker asks for it only once it is there.
    wait_for("a key", || {
        keyboard.key_press(KEY_A);
        (locker.key_events() > 0).then_some(())
    });
}

/// Without a locker of the session's own, nobody would get in again.
#[test]
fn whoever_locked_by_hand_can_unlock_before_sleep() {
    let Some(session) = Session::new() else {
        return;
    };
    // The desktop's own is there if it is installed here.
    set_locker(&session, &Value::Null);
    let (system, held, _) = serve_logind(&session);
    let (_compositor, _socket) = session.start();
    wait_for("the hold", || is_held(&held).filter(|is| *is));
    let locker = locked_by_a_locker(&session);
    prepare_for_sleep(&system, true);
    wait_for("the release", || is_held(&held).filter(|is| !is));
    unlock(&session, locker);
}

type Held = std::sync::Arc<std::sync::Mutex<Vec<UnixStream>>>;
type Holder = std::sync::Arc<std::sync::Mutex<String>>;

/// The session's bus is the system's as well, in these tests.
fn serve_logind(session: &Session) -> (Connection, Held, Holder) {
    let (held, holder) = (Held::default(), Holder::default());
    let logind = Logind {
        held: std::sync::Arc::clone(&held),
        holder: std::sync::Arc::clone(&holder),
    };
    let system = icedtea_bus::connect(
        zbus::connection::Builder::address(session.address.as_str())
            .serve_at("/org/freedesktop/login1", logind)
            .name("org.freedesktop.login1"),
    );
    (system.expect("serve logind"), held, holder)
}

fn set_locker(session: &Session, locker: &Value) {
    let schema = icedtea_registry_schema::schema();
    let store = icedtea_registry::store::Store::open(&session.registry(), schema);
    let store = store.expect("registry");
    store
        .set("/org/icedtea/power/locker_command", locker)
        .expect("set");
}

/// Whether sleep is held, if it ever was.
fn is_held(held: &Held) -> Option<bool> {
    let held = held.lock().expect("held");
    let mut last = held.last()?;
    last.set_nonblocking(true).expect("nonblocking");
    Some(std::io::Read::read(&mut last, &mut [0]).is_err())
}

fn prepare_for_sleep(logind: &Connection, is_near: bool) {
    logind
        .emit_signal(
            None::<&str>,
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "PrepareForSleep",
            &is_near,
        )
        .expect("emit");
}

fn sleep_without_the_session_daemon(has_settings: bool) {
    let Some(session) = Session::new() else {
        return;
    };
    let (system, held, holder) = serve_logind(&session);
    let registry = session.registry();
    let schema = icedtea_registry_schema::schema();
    let store = icedtea_registry::store::Store::open(&registry, schema).expect("registry");
    let locker = Value::Str("true".to_string());
    store
        .set("/org/icedtea/power/locker_command", &locker)
        .expect("set");
    // Only one can have it open.
    let _store = (!has_settings).then_some(store);
    let (_compositor, socket) = session.start_with(|compositor| {
        compositor.env("ICEDTEA_REGISTRY_DB", &registry);
    });
    let is_held = || is_held(&held);
    let prepare = |from: &Connection, to: Option<&str>, sleep: bool| {
        from.emit_signal(
            to,
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "PrepareForSleep",
            &sleep,
        )
        .expect("emit");
    };
    wait_for("the hold", || (is_held() == Some(true)).then_some(()));
    // Anyone can say that, to all or to one, but nobody else is logind.
    let compositor = holder.lock().expect("holder").clone();
    prepare(&session.conn, None, true);
    prepare(&session.conn, Some(&compositor), true);
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(is_held(), Some(true));
    assert_eq!(session.lock_screen(), (false, ABSENT));

    prepare(&system, None, true);
    wait_for("the release", || (is_held() == Some(false)).then_some(()));
    assert_eq!(session.call("IsLocked"), Some(true));
    assert_eq!(session.lock_screen(), (true, ABSENT));
    assert!(is_black(&socket));
    session.refuses_a_stranger(&socket);
    prepare(&system, None, false);
    wait_for("the hold, again", || {
        (is_held() == Some(true)).then_some(())
    });
    let locker = locked_by_a_locker(&session);
    unlock(&session, locker);
}

/// Whoever is about to start a program has all sockets of this one for a moment.
// Mutation check: only close the connection of a locker that is dropped.
#[test]
fn a_locker_that_is_dropped_is_gone_at_once() {
    use std::os::unix::process::CommandExt as _;
    let Some(session) = Session::new() else {
        return;
    };
    let (_compositor, _) = session.start_with_outputs(1);
    let locker = locked_by_a_locker(&session);
    let (tell, is_forked) = std::io::pipe()
        .map(|(reader, writer)| (writer, reader))
        .expect("a pipe");
    let start = std::thread::spawn(move || {
        let mut command = Command::new("true");
        // SAFETY: it writes and sleeps, and nothing else.
        unsafe {
            command.pre_exec(move || {
                rustix::io::write(&tell, b"x")?;
                std::thread::sleep(Duration::from_secs(1));
                Ok(())
            });
        }
        command.status().expect("true")
    });
    rustix::io::read(&is_forked, &mut [0; 1]).expect("the other program");
    drop(locker);
    let locker = locked_by_a_locker(&session);
    unlock(&session, locker);
    assert!(start.join().expect("the other thread").success());
}

/// What turns the screen off after a while waits for somebody to be there again to turn it on.
#[test]
fn a_dark_screen_wakes_at_the_first_key() {
    let Some(session) = Session::new() else {
        return;
    };
    let (_compositor, socket) = session.start_with_outputs(2);
    let mut keyboard = session.keyboard();
    let locker = locked_by_a_locker(&session);
    let mut power = OutputPowerClient::spawn(&socket, "HEADLESS-2");
    let is_on = || {
        let outputs = OutputManagerClient::outputs(&socket);
        outputs.iter().all(|output| output.enabled)
    };
    // The second time, somebody was there just before.
    for _ in 0..2 {
        let mut idle = IdleNotifyClient::spawn(&socket);
        idle.notification(50);
        assert!(idle.wait_idled());
        power.set(false);
        assert!(!is_on());
        keyboard.key_press(30);
        keyboard.pump();
        assert!(idle.resumed_within(1000), "it stays dark");
        power.set(true);
        assert!(is_on());
    }
    unlock(&session, locker);
}
