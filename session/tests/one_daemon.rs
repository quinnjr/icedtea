//! There is one session daemon: a second one leaves the locking to the first. But a
//! program that only takes its name does not end the locking.

use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_bus::Connection;
use zbus::{OwnedFd, OwnedObjectPath, OwnedVariant};

mod support;

use support::{PrivateBus, SKIP_MARKER, spawn};

const LOGIND_PATH: &str = "/org/freedesktop/login1";
const SESSION_PATH: &str = "/org/freedesktop/login1/session/c1";

/// logind, which notes what is inhibited, and may have someone lock at that very
/// moment. The session "ends" is gone once it was looked up, and
/// of "fails" and "hangs" logind cannot say any more then, or says nothing.
#[derive(Default, Clone)]
struct Logind(Arc<Mutex<Vec<String>>>, Arc<AtomicBool>, Arc<AtomicBool>);

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.login1")]
enum LoginError {
    #[zbus(error)]
    Zbus(zbus::Error),
    NoSuchSession(String),
    NoSessionForPID(String),
    Busy(String),
}

#[zbus::interface(name = "org.freedesktop.login1.Manager")]
impl Logind {
    async fn get_session(&self, id: &str) -> Result<OwnedObjectPath, LoginError> {
        match id {
            "gone" => Err(LoginError::NoSuchSession(String::new())),
            "ends" if self.2.swap(true, Ordering::SeqCst) => {
                Err(LoginError::NoSuchSession(String::new()))
            }
            "fails" if self.2.swap(true, Ordering::SeqCst) => Err(LoginError::Busy(String::new())),
            "hangs" if self.2.swap(true, Ordering::SeqCst) => std::future::pending().await,
            "busy" => Err(LoginError::Busy(String::new())),
            _ => Ok(SESSION_PATH.try_into().expect("a path")),
        }
    }

    /// The daemon is a service of the user manager, which is in no session.
    #[zbus(name = "GetSessionByPID")]
    fn get_session_by_pid(&self, _pid: u32) -> Result<OwnedObjectPath, LoginError> {
        Err(LoginError::NoSessionForPID(String::new()))
    }

    async fn inhibit(
        &self,
        what: &str,
        _who: &str,
        _why: &str,
        _mode: &str,
        #[zbus(connection)] bus: &zbus::Connection,
    ) -> OwnedFd {
        if self.1.load(Ordering::Relaxed) {
            let session = "org.freedesktop.login1.Session";
            bus.emit_signal(None::<&str>, SESSION_PATH, session, "Lock", &())
                .await
                .expect("emit");
        }
        self.0.lock().expect("lock").push(what.to_string());
        let null = std::fs::File::open("/dev/null").expect("open");
        std::os::fd::OwnedFd::from(null).into()
    }
}

/// The notification daemon, which notes the titles, the texts, and what is taken away.
#[derive(Default, Clone)]
struct Notifications(
    Arc<Mutex<Vec<String>>>,
    Arc<Mutex<Vec<String>>>,
    Arc<Mutex<Vec<u32>>>,
);

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Notifications {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        _app: &str,
        _replaces: u32,
        _icon: &str,
        summary: &str,
        body: &str,
        _actions: Vec<String>,
        _hints: std::collections::HashMap<String, OwnedVariant>,
        _timeout: i32,
    ) -> u32 {
        self.1.lock().expect("lock").push(body.to_string());
        self.0.lock().expect("lock").push(summary.to_string());
        1
    }

    fn close_notification(&self, id: u32) {
        self.2.lock().expect("lock").push(id);
    }
}

/// The same, and it takes a while to show one.
struct Slow(Notifications);

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Slow {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app: &str,
        replaces: u32,
        icon: &str,
        summary: &str,
        body: &str,
        actions: Vec<String>,
        hints: std::collections::HashMap<String, OwnedVariant>,
        timeout: i32,
    ) -> u32 {
        std::thread::sleep(Duration::from_secs(1));
        (self.0).notify(app, replaces, icon, summary, body, actions, hints, timeout)
    }
}

/// Which notifications were taken away.
struct Closes(Arc<Mutex<Vec<u32>>>);

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Closes {
    fn close_notification(&self, id: u32) {
        self.0.lock().expect("lock").push(id);
    }
}

/// A compositor that has a lock, though a screen may still show the desktop.
struct Locking(Arc<AtomicBool>);

#[zbus::interface(name = "org.icedtea.Compositor")]
impl Locking {
    fn lock_screen(&self) -> (bool, u8) {
        (true, icedtea_contract::LockScreenState::Shown as u8)
    }

    fn is_locked(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// A compositor that nobody locks.
struct Open;

#[zbus::interface(name = "org.icedtea.Compositor")]
impl Open {
    fn lock_screen(&self) -> (bool, u8) {
        (false, icedtea_contract::LockScreenState::Absent as u8)
    }

    fn is_locked(&self) -> bool {
        false
    }
}

/// The login session, which passes on what it is asked for.
struct LoginSession;

#[zbus::interface(name = "org.freedesktop.login1.Session")]
impl LoginSession {
    #[zbus(name = "Lock")]
    async fn ask_for_lock(&self, #[zbus(connection)] bus: &zbus::Connection) {
        let session = "org.freedesktop.login1.Session";
        bus.emit_signal(None::<&str>, SESSION_PATH, session, "Lock", &())
            .await
            .expect("emit");
    }
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Login {
    bus: PrivateBus,
    conn: Connection,
    inhibited: Logind,
    dir: tempfile::TempDir,
}

impl Login {
    fn new() -> Option<Self> {
        let bus = spawn()?;
        let inhibited = Logind::default();
        let conn = icedtea_bus::connect(
            zbus::connection::Builder::address(bus.address.as_str())
                .serve_at(LOGIND_PATH, inhibited.clone())
                .name("org.freedesktop.login1"),
        )
        .expect("a fake logind");
        let dir = tempfile::tempdir().expect("tempdir");
        // Whether the desktop's own locker works depends on where this runs.
        let store = icedtea_registry::Store::open(
            &dir.path().join("registry.redb"),
            icedtea_registry_schema::schema(),
        );
        store
            .expect("a store")
            .set(
                icedtea_registry_schema::power::LOCKER_COMMAND,
                &icedtea_registry::Value::Null,
            )
            .expect("no locker");
        Some(Self {
            bus,
            conn,
            inhibited,
            dir,
        })
    }

    fn start(&self) -> Daemon {
        self.start_logging(Stdio::null())
    }

    fn start_logging(&self, log: Stdio) -> Daemon {
        Daemon(self.command(log).spawn().expect("the daemon"))
    }

    fn command(&self, log: Stdio) -> Command {
        let mut daemon = Command::new(env!("CARGO_BIN_EXE_icedtea-session"));
        daemon
            .env("DBUS_SESSION_BUS_ADDRESS", &self.bus.address)
            .env("DBUS_SYSTEM_BUS_ADDRESS", &self.bus.address)
            .env("XDG_SESSION_ID", "c1")
            .env("XDG_RUNTIME_DIR", self.dir.path())
            .env("ICEDTEA_REGISTRY_DB", self.dir.path().join("registry.redb"))
            .env_remove("WAYLAND_DISPLAY")
            .env("RUST_LOG", "info")
            .env("NO_COLOR", "1")
            .stdout(log)
            .stderr(Stdio::null());
        daemon
    }

    /// The daemon on a session bus where each answer takes this long.
    fn start_on_slow_bus(&self, delay: Duration) -> Daemon {
        self.start_with_slow("DBUS_SESSION_BUS_ADDRESS", 0, delay)
    }

    /// The daemon with this bus as slow as that on each connection after so many.
    fn start_with_slow(&self, bus_address: &str, after: usize, delay: Duration) -> Daemon {
        let path = self.dir.path().join("slow-bus");
        let _ = std::fs::remove_file(&path);
        let slow = UnixListener::bind(&path).expect("a socket");
        let address = self.bus.address.strip_prefix("unix:path=").expect("a path");
        let bus = address.split(',').next().expect("a path").to_string();
        std::thread::spawn(move || {
            for (i, client) in slow.incoming().map_while(Result::ok).enumerate() {
                let delay = if i < after { Duration::ZERO } else { delay };
                let bus = UnixStream::connect(&bus).expect("the bus");
                let (from, to) = (client.try_clone(), bus.try_clone());
                let (from, to) = (from.expect("clone"), to.expect("clone"));
                std::thread::spawn(move || pass_on(from, to, Duration::ZERO));
                std::thread::spawn(move || pass_on(bus, client, delay));
            }
        });
        let mut daemon = self.command(Stdio::null());
        daemon.env(bus_address, format!("unix:path={}", path.display()));
        Daemon(daemon.spawn().expect("the daemon"))
    }

    /// The daemon, with `sees` told what it sends on each connection to this bus before that
    /// gets there, and given the connection.
    fn start_watched(
        &self,
        bus_address: &str,
        sees: impl Fn(&[u8], &UnixStream) + Send + Clone + 'static,
    ) -> Daemon {
        let path = self.dir.path().join(format!("watched-{bus_address}"));
        let watched = UnixListener::bind(&path).expect("a socket");
        let address = self.bus.address.strip_prefix("unix:path=").expect("a path");
        let bus = address.split(',').next().expect("a path").to_string();
        std::thread::spawn(move || {
            for client in watched.incoming().map_while(Result::ok) {
                let bus = UnixStream::connect(&bus).expect("the bus");
                let (from, to) = (client.try_clone(), bus.try_clone());
                let (from, to) = (from.expect("clone"), to.expect("clone"));
                let own = client.try_clone().expect("clone");
                let sees = sees.clone();
                std::thread::spawn(move || {
                    pass_on_seen(from, to, Duration::ZERO, |bytes| sees(bytes, &own))
                });
                std::thread::spawn(move || pass_on(bus, client, Duration::ZERO));
            }
        });
        let mut daemon = self.command(Stdio::null());
        daemon.env(bus_address, format!("unix:path={}", path.display()));
        Daemon(daemon.spawn().expect("the daemon"))
    }

    fn notifications(&self) -> Notifications {
        let told = Notifications::default();
        let path = "/org/freedesktop/Notifications";
        let served = self.conn.serve_at(path, told.clone());
        assert!(served.expect("serve"));
        self.conn
            .request_name("org.freedesktop.Notifications")
            .expect("the notifications");
        told
    }

    fn inhibits(&self) -> usize {
        self.inhibited.0.lock().expect("lock").len()
    }
}

/// What is read from `from`, but later.
fn pass_on(from: UnixStream, to: UnixStream, delay: Duration) {
    pass_on_seen(from, to, delay, |_| {});
}

fn pass_on_seen(mut from: UnixStream, mut to: UnixStream, delay: Duration, sees: impl Fn(&[u8])) {
    let mut bytes = [0; 4096];
    while let Ok(count @ 1..) = from.read(&mut bytes) {
        std::thread::sleep(delay);
        let bytes = &mut bytes[..count];
        // No file descriptors get through here, so the bus is not to send any.
        let ask = b"NEGOTIATE_UNIX_FD";
        if let Some(at) = bytes.windows(ask.len()).position(|part| part == ask) {
            bytes[at] = b'X';
        }
        sees(bytes);
        if to.write_all(bytes).is_err() {
            break;
        }
    }
    let _ = to.shutdown(std::net::Shutdown::Both);
}

fn has(bytes: &[u8], word: &str) -> bool {
    bytes
        .windows(word.len())
        .any(|part| part == word.as_bytes())
}

fn wait_for(what: &str, mut is_so: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !is_so() {
        assert!(Instant::now() < deadline, "no {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_second_daemon_leaves_the_locking_to_the_first() {
    let Some(login) = Login::new() else {
        eprintln!("{SKIP_MARKER} no dbus-daemon");
        return;
    };
    let first = login.start();
    wait_for("inhibitors", || login.inhibits() == 2);
    let mut second = login.start();
    let mut status = None;
    wait_for("end of the second", || {
        status = second.0.try_wait().expect("wait");
        status.is_some()
    });
    assert!(status.is_some_and(|status| status.success()), "{status:?}");
    assert_eq!(login.inhibits(), 2, "it held something");
    drop(first);
    let _third = login.start();
    wait_for("other daemon to take over", || login.inhibits() == 4);
}

/// Once the login session is gone nothing can lock the desktop. The daemon says so to its unit,
/// whether it runs then, is about to, or is started later. But not if logind cannot tell, nor for
/// another session, nor if there never was one: that desktop goes on without a lock.
// Mutation checks: go by any failure, or by none; by what the pid says; do not look again once
// subscribed, or for as long as it takes; by the end of any session, or of none.
#[test]
fn a_daemon_whose_login_session_is_gone_says_so() {
    let Some(login) = Login::new() else {
        eprintln!("{SKIP_MARKER} no dbus-daemon");
        return;
    };
    let gone = Some(i32::from(icedtea_session::logind::LOGIN_GONE));
    for (id, code) in [
        ("gone", gone),
        ("ends", gone),
        ("", Some(1)),
        ("busy", Some(1)),
    ] {
        let mut daemon = login.command(Stdio::null());
        let status = daemon.env("XDG_SESSION_ID", id).status().expect("run");
        assert_eq!(status.code(), code, "{id:?}");
    }

    for id in ["fails", "hangs"] {
        login.inhibited.2.store(false, Ordering::SeqCst);
        let start = Instant::now();
        let mut daemon = login.command(Stdio::null());
        let daemon = daemon.env("XDG_SESSION_ID", id).spawn();
        let _daemon = Daemon(daemon.expect("the daemon"));
        // Both, or the next one may be taken for this.
        wait_for("the daemon to go on", || login.inhibits() == 2);
        assert!(login.inhibited.2.load(Ordering::SeqCst), "control");
        // Nothing locks until then.
        assert!(start.elapsed() < Duration::from_secs(6), "{id}");
        login.inhibited.0.lock().expect("lock").clear();
    }

    let mut daemon = login.start();
    wait_for("the daemon to run", || login.inhibits() > 0);
    let removed = |id: &str| {
        let path = format!("{LOGIND_PATH}/session/{id}");
        let path = OwnedObjectPath::try_from(path).expect("a path");
        let manager = "org.freedesktop.login1.Manager";
        let signal = (None::<&str>, LOGIND_PATH, manager, "SessionRemoved");
        let (to, at, iface, member) = signal;
        let sent = login.conn.emit_signal(to, at, iface, member, &(id, path));
        sent.expect("emit");
    };
    removed("c2");
    std::thread::sleep(Duration::from_millis(500));
    assert!(daemon.0.try_wait().expect("wait").is_none(), "not this one");
    removed("c1");
    let mut status = None;
    wait_for("the daemon to end", || {
        status = daemon.0.try_wait().expect("wait");
        status.is_some()
    });
    assert_eq!(status.and_then(|status| status.code()), gone);
}

/// A slow bus is not one without another daemon, nor is each caller on it a stranger.
// Mutation check: give the claim, or the look at who calls, the limit of the compositor.
#[test]
fn a_slow_bus_is_waited_for() {
    const SLOW: Duration = Duration::from_millis(900);
    let Some(login) = Login::new() else {
        eprintln!("{SKIP_MARKER} no dbus-daemon");
        return;
    };
    let first = login.start();
    wait_for("inhibitors", || login.inhibits() == 2);
    let mut second = login.start_on_slow_bus(SLOW);
    let mut status = None;
    wait_for("end of the second", || {
        status = second.0.try_wait().expect("wait");
        status.is_some()
    });
    assert!(status.is_some_and(|status| status.success()), "{status:?}");
    assert_eq!(login.inhibits(), 2, "it held something");
    drop(first);

    let _slow = login.start_on_slow_bus(SLOW);
    wait_for("inhibitors", || login.inhibits() == 4);
    use icedtea_session::service::{SESSION_BUS_NAME, SESSION_IFACE, SESSION_PATH};
    let name = Some(SESSION_BUS_NAME);
    let (path, interface) = (SESSION_PATH, Some(SESSION_IFACE));
    let until = icedtea_contract::Expiry::of_now();
    let called = login
        .conn
        .call_method(name, path, interface, "Suspend", &until);
    // The logind here cannot, but it was asked.
    let called = called.expect_err("it cannot");
    let (error, text) = icedtea_bus::answered(&called).expect("an answer");
    assert_eq!(
        error.as_str(),
        "org.freedesktop.DBus.Error.Failed",
        "{text:?}"
    );
}

/// A daemon that is slow to do what it is asked, as it may be on a slow bus, does it.
// Mutation check: give the call a limit.
#[test]
fn the_command_waits_for_what_becomes_of_it() {
    struct Slow;

    #[zbus::interface(name = "org.icedtea.Session")]
    impl Slow {
        fn suspend(&self) {
            std::thread::sleep(icedtea_registry::bus::PATIENCE + Duration::from_secs(1));
        }
    }

    let Some(login) = Login::new() else {
        eprintln!("{SKIP_MARKER} no dbus-daemon");
        return;
    };
    use icedtea_session::service::{SESSION_BUS_NAME, SESSION_PATH as PATH};
    let served = login.conn.serve_at(PATH, Slow);
    assert!(served.expect("serve"));
    login.conn.request_name(SESSION_BUS_NAME).expect("the name");
    let status = login.command(Stdio::null()).arg("suspend").status();
    assert!(status.is_ok_and(|status| status.success()));
}

/// A registry daemon that hangs is one that cannot be read.
// Mutation check: connect to the registry without a limit for the calls.
#[test]
fn a_registry_that_hangs_is_told_of() {
    let Some(login) = Login::new() else {
        eprintln!("{SKIP_MARKER} no dbus-daemon");
        return;
    };
    let told = login.notifications();
    let _hung = icedtea_bus::connect(
        zbus::connection::Builder::address(login.bus.address.as_str())
            .name(icedtea_registry::REGISTRY_BUS_NAME),
    )
    .expect("one that takes calls and answers none");
    let mut daemon = login.command(Stdio::null());
    daemon.env_remove("ICEDTEA_REGISTRY_DB");
    let _daemon = Daemon(daemon.spawn().expect("the daemon"));
    wait_for("notice", || {
        *told.0.lock().expect("lock") == ["This computer is not locked"]
    });
}

#[test]
fn a_program_that_takes_the_name_does_not_end_the_locking() {
    let Some(login) = Login::new() else {
        eprintln!("{SKIP_MARKER} no dbus-daemon");
        return;
    };
    let told = login.notifications();
    let name = icedtea_session::service::SESSION_BUS_NAME;
    login.conn.request_name(name).expect("the name");
    let mut daemon = login.start();
    wait_for("inhibitors", || login.inhibits() == 2);
    wait_for("warning", || {
        *told.0.lock().expect("lock") == ["Locking may not work"]
    });
    assert!(daemon.0.try_wait().expect("wait").is_none(), "it ended");
    login.conn.release_name(name).expect("release");
    let bus =
        icedtea_bus::block_on(zbus::fdo::DBusProxy::new(login.conn.inner())).expect("the bus");
    wait_for("owner of the name", || {
        icedtea_bus::block_on(bus.name_has_owner(name.try_into().expect("a name")))
            .expect("an answer")
    });
}

/// Without the connection that has its name nobody can ask it for a lock, and without the one
/// to logind nothing holds up sleep. It says that it failed, so that it is started again.
// Mutation check: do not watch one of the two.
#[test]
fn a_daemon_that_lost_what_it_is_asked_by_ends() {
    for (bus, sent) in [
        ("DBUS_SESSION_BUS_ADDRESS", "RequestName"),
        ("DBUS_SYSTEM_BUS_ADDRESS", "handle-power-key"),
    ] {
        let Some(login) = Login::new() else {
            eprintln!("{SKIP_MARKER} no dbus-daemon");
            return;
        };
        let found = Arc::<Mutex<Option<UnixStream>>>::default();
        let sink = Arc::clone(&found);
        let mut daemon = login.start_watched(bus, move |bytes, conn| {
            if has(bytes, sent) {
                *sink.lock().expect("lock") = conn.try_clone().ok();
            }
        });
        let names =
            icedtea_bus::block_on(zbus::fdo::DBusProxy::new(login.conn.inner())).expect("the bus");
        let name = icedtea_session::service::SESSION_BUS_NAME;
        let has_name =
            || icedtea_bus::block_on(names.name_has_owner(name.try_into().expect("a name")));
        wait_for("name", || has_name().expect("an answer"));
        wait_for(sent, || found.lock().expect("lock").is_some());
        std::thread::sleep(Duration::from_millis(300));
        assert!(daemon.0.try_wait().expect("wait").is_none(), "{sent}");
        let conn = found.lock().expect("lock").take().expect("a connection");
        conn.shutdown(std::net::Shutdown::Both).expect("cut");
        let mut status = None;
        wait_for("end", || {
            status = daemon.0.try_wait().expect("wait");
            status.is_some()
        });
        assert_eq!(status.and_then(|status| status.code()), Some(1), "{sent}");
    }
}

/// Whoever had the name may be gone by the time that the daemon asks who it is.
// Mutation check: take that for a failure.
#[test]
fn a_name_that_is_free_by_now_is_taken_at_once() {
    let Some(login) = Login::new() else {
        eprintln!("{SKIP_MARKER} no dbus-daemon");
        return;
    };
    let name = icedtea_session::service::SESSION_BUS_NAME;
    login.conn.request_name(name).expect("the name");
    let (conn, released) = (login.conn.clone(), Arc::<Mutex<Option<Instant>>>::default());
    let at = Arc::clone(&released);
    let _daemon = login.start_watched("DBUS_SESSION_BUS_ADDRESS", move |bytes, _| {
        if has(bytes, "GetConnectionUnixProcessID") && at.lock().expect("lock").is_none() {
            conn.release_name(name).expect("release");
            *at.lock().expect("lock") = Some(Instant::now());
        }
    });
    wait_for("question", || released.lock().expect("lock").is_some());
    let bus =
        icedtea_bus::block_on(zbus::fdo::DBusProxy::new(login.conn.inner())).expect("the bus");
    wait_for("owner of the name", || {
        icedtea_bus::block_on(bus.name_has_owner(name.try_into().expect("a name")))
            .expect("an answer")
    });
    let took = released.lock().expect("lock").expect("a time").elapsed();
    assert!(took < Duration::from_secs(4), "{took:?}");
}

/// Here the user hears of it, as there are no settings that name a locker. By itself
/// the daemon says so only later.
#[test]
fn a_lock_that_is_asked_for_while_the_daemon_starts_is_not_lost() {
    let Some(login) = Login::new() else {
        eprintln!("{SKIP_MARKER} no dbus-daemon");
        return;
    };
    let told = login.notifications();
    login.inhibited.1.store(true, Ordering::Relaxed);
    let _daemon = login.start();
    wait_for("inhibitors", || login.inhibits() == 2);
    let deadline = Instant::now() + Duration::from_secs(5);
    while told.0.lock().expect("lock").is_empty() {
        assert!(Instant::now() < deadline, "the lock was lost");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Without a lock command the daemon tells the user, by what is to be done about it. Whoever asked
/// says the same to the menu, and shows no notice of its own: an earlier one of those goes.
// Mutation checks: let the daemon answer as for a slow locker; have whoever asked tell as well, or
// leave the earlier notice.
#[test]
fn that_there_is_no_locker_is_told_once() {
    let Some(login) = Login::new() else {
        eprintln!("{SKIP_MARKER} no dbus-daemon");
        return;
    };
    let told = login.notifications();
    let server = &login.conn;
    let path = icedtea_contract::COMPOSITOR_PATH;
    assert!(server.serve_at(path, Open).expect("serve"));
    assert!(server.serve_at(SESSION_PATH, LoginSession).expect("serve"));
    let name = icedtea_contract::COMPOSITOR_BUS_NAME;
    login.conn.request_name(name).expect("a name");
    let owner = login.conn.unique_name().expect("a name");
    let notice = login.dir.path().join("icedtea-session-notice");
    std::fs::write(&notice, format!("{owner} 5")).expect("write");
    let _daemon = login.start();
    let bus =
        icedtea_bus::block_on(zbus::fdo::DBusProxy::new(login.conn.inner())).expect("the bus");
    let name = icedtea_session::service::SESSION_BUS_NAME;
    wait_for("daemon", || {
        let owner = icedtea_bus::block_on(bus.name_has_owner(name.try_into().expect("a name")));
        owner.expect("an answer")
    });
    let mut lock = login.command(Stdio::null());
    let lock = lock.arg("lock").stderr(Stdio::piped()).output();
    let lock = lock.expect("run it");
    assert_eq!(lock.status.code(), Some(1));
    let text = "Run “registry unset /org/icedtea/power/locker_command";
    let answer = String::from_utf8_lossy(&lock.stderr);
    assert!(answer.contains(text), "{answer}");
    let texts = told.1.lock().expect("lock").clone();
    assert!(texts.len() == 1 && texts[0].contains(text), "{texts:?}");
    assert_eq!(*told.2.lock().expect("lock"), [5]);
}

/// A registry that says nothing.
struct Hangs;

#[zbus::interface(name = "org.icedtea.Registry")]
impl Hangs {
    async fn get(&self, _path: &str) -> (u8, Vec<u8>, bool) {
        std::future::pending().await
    }
}

/// Whoever asks for a lock while the settings are read hears that it has not locked, and nothing
/// of the settings. The daemon says that these cannot be read once that has taken too long.
// Mutation checks: answer that it is locked; say so at once, or never.
#[test]
fn a_lock_that_waits_for_the_settings_is_not_said_to_be_there() {
    let Some(login) = Login::new() else {
        eprintln!("{SKIP_MARKER} no dbus-daemon");
        return;
    };
    let told = login.notifications();
    let server = &login.conn;
    let path = icedtea_contract::COMPOSITOR_PATH;
    assert!(server.serve_at(path, Open).expect("serve"));
    assert!(server.serve_at(SESSION_PATH, LoginSession).expect("serve"));
    let path = icedtea_registry::REGISTRY_PATH;
    assert!(server.serve_at(path, Hangs).expect("serve"));
    for name in [
        icedtea_contract::COMPOSITOR_BUS_NAME,
        icedtea_registry::REGISTRY_BUS_NAME,
    ] {
        server.request_name(name).expect("a name");
    }
    let mut daemon = login.command(Stdio::null());
    let daemon = daemon.env_remove("ICEDTEA_REGISTRY_DB").spawn();
    let started = Instant::now();
    let _daemon = Daemon(daemon.expect("the daemon"));
    wait_for("inhibitors", || login.inhibits() == 2);
    let bus =
        icedtea_bus::block_on(zbus::fdo::DBusProxy::new(login.conn.inner())).expect("the bus");
    let name = icedtea_session::service::SESSION_BUS_NAME;
    wait_for("daemon", || {
        let owner = icedtea_bus::block_on(bus.name_has_owner(name.try_into().expect("a name")));
        owner.expect("an answer")
    });
    let mut lock = login.command(Stdio::null());
    let lock = lock.arg("lock").stderr(Stdio::piped()).output();
    let lock = lock.expect("run it");
    assert_eq!(lock.status.code(), Some(1));
    let cannot = "The settings cannot be read";
    let texts = || told.1.lock().expect("lock").clone();
    let is_told = || texts().iter().filter(|text| text.contains(cannot)).count();
    let answer = String::from_utf8_lossy(&lock.stderr);
    if started.elapsed() < Duration::from_secs(9) {
        assert!(!answer.contains(cannot), "{answer}");
        assert_eq!(is_told(), 0, "{:?}", texts());
        // That it is not locked is said by whoever asked.
        assert_eq!(texts().len(), 1, "{:?}", texts());
    }
    wait_for("notice", || is_told() > 0);
    assert!(started.elapsed() >= Duration::from_secs(10));
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(is_told(), 1, "{:?}", texts());
}

/// A compositor that ends before it answers, unless it `answers`.
struct Crashes {
    asked: Mutex<std::sync::mpsc::Sender<()>>,
    answers: bool,
    /// It does not say how the screen is, but only when that changes.
    is_silent: bool,
}

#[zbus::interface(name = "org.icedtea.Compositor")]
impl Crashes {
    async fn lock_screen(&self) -> (bool, u8) {
        if self.is_silent {
            std::future::pending::<()>().await;
        }
        (false, icedtea_contract::LockScreenState::Absent as u8)
    }

    fn is_locked(&self) -> bool {
        false
    }

    async fn quit(&self, _until: icedtea_contract::Expiry) {
        let _ = self.asked.lock().expect("lock").send(());
        if !self.answers {
            std::future::pending::<()>().await;
        }
    }
}

/// The state of the desktop for systemd once the compositor has crashed.
struct Unit(&'static str);

#[zbus::interface(name = "org.freedesktop.systemd1.Unit")]
impl Unit {
    #[zbus(property)]
    fn active_state(&self) -> &str {
        self.0
    }
}

struct Service(&'static str);

#[zbus::interface(name = "org.freedesktop.systemd1.Service")]
impl Service {
    #[zbus(property)]
    fn result(&self) -> &str {
        self.0
    }
}

/// What becomes of whoever asked for a logout.
#[derive(Clone, Copy, PartialEq)]
enum Asker {
    /// It goes with the panel, or the user ends it.
    Killed,
    /// It has its answer, and the compositor ends later.
    Answered,
    /// It waits, and sees the crash. There is a notification daemon for it all the time.
    Waits,
}

/// A logout and what goes along with it.
#[derive(Clone, Copy)]
struct Logout {
    asker: Asker,
    /// The login session it was asked for in.
    login: Option<&'static str>,
    /// How many seconds before the crash it was asked for.
    age: u64,
    /// How long it takes until there is another compositor, if this one crashes.
    crash: Option<u64>,
    /// Whether the daemon ends before the crash, and is there again after it.
    is_daemon_new: bool,
    /// Whether the new compositor says how the screen is only when that changes.
    is_silent: bool,
    is_told: bool,
}

/// The user hears once of each logout that a crash took, when there is somebody to show it, from
/// whoever is left. Nothing is said of one that has not come to an end, or of one long ago.
// Mutation checks: leave no word of it, or take it back with the answer; do not look when there is
// a compositor, or only when that says how the screen is; do not try again to show it; leave the
// word when it is told; do not wait for whoever asked; go by neither the age nor the compositor;
// have each look wait for the one before, or keep others from reading the word.
#[test]
fn a_logout_that_a_crash_took_is_told_of_once() {
    use Asker::{Answered, Killed, Waits};
    let menu = Logout {
        asker: Killed,
        login: Some("c1"),
        age: 0,
        crash: Some(0),
        is_daemon_new: false,
        is_silent: false,
        is_told: true,
    };
    let rows = [
        ("menu", menu),
        (
            "4 s",
            Logout {
                crash: Some(4),
                ..menu
            },
        ),
        (
            "9 s",
            Logout {
                crash: Some(9),
                ..menu
            },
        ),
        (
            "another daemon",
            Logout {
                is_daemon_new: true,
                ..menu
            },
        ),
        (
            "answered",
            Logout {
                asker: Answered,
                ..menu
            },
        ),
        (
            "answered, another daemon",
            Logout {
                asker: Answered,
                is_daemon_new: true,
                ..menu
            },
        ),
        (
            "no login",
            Logout {
                login: None,
                ..menu
            },
        ),
        (
            "ssh",
            Logout {
                login: Some("c7"),
                ..menu
            },
        ),
        (
            "silent",
            Logout {
                is_silent: true,
                ..menu
            },
        ),
        (
            "two tellers",
            Logout {
                asker: Waits,
                ..menu
            },
        ),
        (
            "two tellers, 4 s",
            Logout {
                asker: Waits,
                crash: Some(4),
                ..menu
            },
        ),
        ("a minute ago", Logout { age: 60, ..menu }),
        // It hung, the user gave up, and it went on. That it crashes later is another matter.
        (
            "long ago",
            Logout {
                age: 121,
                is_told: false,
                ..menu
            },
        ),
        (
            "no crash",
            Logout {
                crash: None,
                is_told: false,
                ..menu
            },
        ),
        (
            "answered, no crash",
            Logout {
                asker: Answered,
                crash: None,
                is_told: false,
                ..menu
            },
        ),
    ];
    std::thread::scope(|scope| {
        for (name, row) in rows {
            let named = std::thread::Builder::new().name(name.to_string());
            named
                .spawn_scoped(scope, move || lose(row))
                .expect("a thread");
        }
    });
}

fn lose(row: Logout) {
    let Some(login) = Login::new() else {
        eprintln!("{SKIP_MARKER} no dbus-daemon");
        return;
    };
    let path = |unit: &str| format!("/org/freedesktop/systemd1/unit/icedtea_2d{unit}");
    let server = &login.conn;
    let served = server.serve_at(path("session_2etarget"), Unit("active"));
    assert!(served.expect("serve"));
    let served = server.serve_at(path("compositor_2eservice"), Service("signal"));
    assert!(served.expect("serve"));
    let named = login.conn.request_name("org.freedesktop.systemd1");
    named.expect("a systemd");

    let (asked, is_asked) = std::sync::mpsc::channel();
    let compositor = |answers, is_silent| {
        let crashes = Crashes {
            asked: Mutex::new(asked.clone()),
            answers,
            is_silent,
        };
        icedtea_bus::connect(
            zbus::connection::Builder::address(login.bus.address.as_str())
                .serve_at(icedtea_contract::COMPOSITOR_PATH, crashes)
                .name(icedtea_contract::COMPOSITOR_BUS_NAME),
        )
        .expect("a compositor")
    };
    let first = compositor(row.asker == Asker::Answered, false);
    let mut daemon = Some(login.start());
    wait_for("daemon", || login.inhibits() == 2);

    let mut logout = login.command(Stdio::null());
    match row.login {
        Some(login) => logout.env("XDG_SESSION_ID", login),
        None => logout.env_remove("XDG_SESSION_ID"),
    };
    let mut logout = Daemon(logout.arg("logout").spawn().expect("run it"));
    let answer = is_asked.recv_timeout(Duration::from_secs(20));
    answer.expect("it asks");
    let waits = match row.asker {
        Asker::Killed => None,
        Asker::Answered => {
            assert!(logout.0.wait().expect("it ends").success());
            None
        }
        Asker::Waits => Some(&mut logout),
    };
    if waits.is_none() {
        drop(logout);
    }
    let word = login.dir.path().join("icedtea-session-Quit.lock");
    let read = || std::fs::read_to_string(&word).expect("read");
    // The daemon takes it for no more than reading, which others can do as well: see
    // `a_logout_is_asked_for_while_the_daemon_reads_of_the_last_one`.
    let reads = std::fs::File::open(&word).expect("its file");
    if row.asker != Asker::Waits {
        reads.lock_shared().expect("nobody waits any more");
    }
    if row.age > 0 {
        let was = read();
        let (asked_at, compositor) = was.split_once(' ').expect("a word");
        let asked_at = asked_at.parse::<u64>().expect("a time") - row.age;
        std::fs::write(&word, format!("{asked_at} {compositor}")).expect("write");
    }
    if row.is_daemon_new {
        daemon = None;
    }
    let told = (row.asker == Asker::Waits).then(|| {
        let (told, path) = (Notifications::default(), "/org/freedesktop/Notifications");
        assert!(server.serve_at(path, Slow(told.clone())).expect("serve"));
        let named = login.conn.request_name("org.freedesktop.Notifications");
        named.expect("the notifications");
        told
    });
    let second = match row.crash {
        Some(after) => {
            first.close().expect("it crashes");
            std::thread::sleep(Duration::from_secs(after));
            compositor(true, row.is_silent)
        }
        None => first,
    };
    let daemon = daemon.unwrap_or_else(|| login.start());
    let changes = std::cell::Cell::new(0_u64);
    let change = || {
        changes.set(changes.get() + 1);
        let (path, iface) = (
            icedtea_contract::COMPOSITOR_PATH,
            icedtea_contract::COMPOSITOR_IFACE,
        );
        let (name, locked) = ("SessionLockChanged", (changes.get(), false));
        let change = second.emit_signal(None::<&str>, path, iface, name, &locked);
        change.expect("say it");
    };
    // The first try to tell is over by then.
    std::thread::sleep(Duration::from_secs(1));
    let tasks = format!("/proc/{}/task", daemon.0.id());
    let threads = || std::fs::read_dir(&tasks).expect("its threads").count();
    if row.is_silent || row.crash.is_none() {
        change();
        std::thread::sleep(Duration::from_secs(1));
        let before = threads();
        (0..10).for_each(|_| change());
        // It gets to one or two of them in a second.
        std::thread::sleep(Duration::from_secs(8));
        assert!(threads() < before + 5, "{before}, then {}", threads());
    }
    let told = told.unwrap_or_else(|| login.notifications());
    let titles = || told.0.lock().expect("lock").clone();
    if row.is_told {
        wait_for("notice", || !titles().is_empty());
        wait_for("end of the word", || read().is_empty());
    }
    // It tries again after 5 s.
    std::thread::sleep(Duration::from_secs(6));
    let expected: &[&str] = if row.is_told {
        &["Could not log out"]
    } else {
        &[]
    };
    assert_eq!(titles(), expected);
    // One whose compositor is there may yet be lost.
    assert_eq!(read().is_empty(), row.crash.is_some());
    if row.is_silent {
        // Those that came while it looked do not keep it from the next one.
        let now = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
        std::fs::write(&word, format!("{} :1.0", now.tv_sec)).expect("write");
        change();
        wait_for("next notice", || titles().len() == 2);
    }
}

/// Nobody can ask for a lock before the daemon hears logind, however long that takes.
// Mutation check: do not wait for that before the name is claimed, or not for long.
#[test]
fn a_lock_that_is_asked_for_at_once_is_not_lost() {
    let Some(login) = Login::new() else {
        eprintln!("{SKIP_MARKER} no dbus-daemon");
        return;
    };
    let told = login.notifications();
    // The first is for calls, which have a limit.
    let slow = Duration::from_millis(500);
    let _daemon = login.start_with_slow("DBUS_SYSTEM_BUS_ADDRESS", 1, slow);
    let bus =
        icedtea_bus::block_on(zbus::fdo::DBusProxy::new(login.conn.inner())).expect("the bus");
    let name = icedtea_session::service::SESSION_BUS_NAME;
    wait_for("daemon", || {
        let owner = icedtea_bus::block_on(bus.name_has_owner(name.try_into().expect("a name")));
        owner.expect("an answer")
    });
    let session = "org.freedesktop.login1.Session";
    let sent = login
        .conn
        .emit_signal(None::<&str>, SESSION_PATH, session, "Lock", &());
    sent.expect("emit");
    let deadline = Instant::now() + Duration::from_secs(5);
    while told.0.lock().expect("lock").is_empty() {
        assert!(Instant::now() < deadline, "the lock was lost");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A notification daemon that hangs does not keep the user from hearing of it from the
/// next one, and is not left with a pile of warnings to show.
// Mutation check: leave out the timeout, or the question before the warning.
#[test]
fn a_notification_daemon_that_hangs_is_not_waited_for() {
    let Some(login) = Login::new() else {
        eprintln!("{SKIP_MARKER} no dbus-daemon");
        return;
    };
    let hung = icedtea_bus::connect(
        zbus::connection::Builder::address(login.bus.address.as_str())
            .name("org.freedesktop.Notifications"),
    )
    .expect("one that takes calls and answers none");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (heard, taken) = (
        icedtea_bus::MessageIterator::from(&hung),
        Arc::clone(&calls),
    );
    std::thread::spawn(move || {
        for message in heard.map_while(Result::ok) {
            let header = message.header();
            let is_call = header.message_type() == zbus::message::Type::MethodCall;
            if let Some(member) = header.member().filter(|_| is_call) {
                taken.lock().expect("lock").push(member.to_string());
            }
        }
    });
    {
        // To be locked, and with nothing: that lasts.
        use icedtea_registry_schema::power::LOCK_IDLE_TIMEOUT_MS;
        let db = login.dir.path().join("registry.redb");
        let store = icedtea_registry::Store::open(&db, icedtea_registry_schema::schema());
        let timeout = icedtea_registry::Value::Uint(600_000);
        let set = store.expect("a store").set(LOCK_IDLE_TIMEOUT_MS, &timeout);
        set.expect("set the timeout");
    }
    let _daemon = login.start();
    // Also a second time, so the first one is over.
    wait_for("questions", || calls.lock().expect("lock").len() > 1);
    hung.release_name("org.freedesktop.Notifications")
        .expect("release");
    let told = login.notifications();
    wait_for("warning", || !told.0.lock().expect("lock").is_empty());
    let calls = calls.lock().expect("lock");
    assert!(
        calls.iter().all(|call| call == "GetServerInformation"),
        "{calls:?}"
    );
}

/// The daemon keeps the locker that is set, whatever else in the registry is
/// damaged: without one the session never locks.
// Mutation check: fail the load on a row that does not decode.
#[test]
fn a_damaged_setting_does_not_cost_the_daemon_its_locker() {
    use icedtea_registry_schema::{behavior, displays, keybindings, launcher, power};
    let Some(login) = Login::new() else {
        eprintln!("{SKIP_MARKER} no dbus-daemon");
        return;
    };
    {
        let db = login.dir.path().join("registry.redb");
        let store = icedtea_registry::Store::open(&db, icedtea_registry_schema::schema())
            .expect("a test store");
        let locker = icedtea_registry::Value::Str("my-own-locker --now".into());
        store
            .set(power::LOCKER_COMMAND, &locker)
            .expect("set the locker");
        for path in [
            behavior::TERMINAL.to_string(),
            keybindings::path_for("close"),
            format!("{}/DP-1", displays::ROOT),
            launcher::recency_path("foot"),
        ] {
            store.set_raw(&path, &[250, 1]).expect("a damaged value");
        }
    }
    let log = login.dir.path().join("log");
    let file = std::fs::File::create(&log).expect("a log");
    let _daemon = login.start_logging(file.into());
    wait_for("locker", || {
        let said = std::fs::read_to_string(&log).expect("the log");
        said.contains("my-own-locker --now")
    });
}

/// A lock setting that is damaged is not one that says not to lock. With the locker
/// damaged the user hears that, and not that there is none; with another the locker is
/// known, and what is damaged counts as yes.
// Mutation check: have `Policy::load` use defaults, or tell `NoLocker` for it.
#[test]
fn a_damaged_lock_setting_does_not_switch_the_lock_off() {
    use icedtea_registry_schema::power;
    for (path, title, text, log_has) in [
        (
            power::LOCKER_COMMAND,
            "This computer is not locked",
            "or set another. It is damaged",
            "the locker_command is damaged",
        ),
        (
            power::LOCK_IDLE_TIMEOUT_MS,
            "A lock setting is damaged",
            "Until then it locks when idle and before sleep",
            "timeout_ms=Some(600000)",
        ),
        (
            power::LOCK_BEFORE_SLEEP,
            "A lock setting is damaged",
            // No idle timeout is set.
            "Until then it locks before sleep",
            "my-own-locker --now",
        ),
    ] {
        let Some(login) = Login::new() else {
            eprintln!("{SKIP_MARKER} no dbus-daemon");
            return;
        };
        {
            let db = login.dir.path().join("registry.redb");
            let store = icedtea_registry::Store::open(&db, icedtea_registry_schema::schema())
                .expect("a test store");
            let locker = icedtea_registry::Value::Str("my-own-locker --now".into());
            store
                .set(power::LOCKER_COMMAND, &locker)
                .expect("set the locker");
            store.set_raw(path, &[250, 1]).expect("a damaged value");
        }
        let told = login.notifications();
        let log = login.dir.path().join("log");
        let file = std::fs::File::create(&log).expect("a log");
        let _daemon = login.start_logging(file.into());
        wait_for("notice", || !told.0.lock().expect("lock").is_empty());
        assert_eq!(told.0.lock().expect("lock")[0], title, "{path}");
        let said = told.1.lock().expect("lock")[0].clone();
        assert!(said.contains(text), "{said}");
        wait_for(log_has, || {
            let said = std::fs::read_to_string(&log).expect("the log");
            said.contains(log_has)
        });
        // Asked for by hand, it is not taken for a computer without a locker either.
        if path == power::LOCKER_COMMAND {
            let session = "org.freedesktop.login1.Session";
            login
                .conn
                .emit_signal(None::<&str>, SESSION_PATH, session, "Lock", &())
                .expect("emit");
            wait_for("second notice", || told.1.lock().expect("lock").len() > 1);
            assert!(told.1.lock().expect("lock")[1].contains(text));
        }
    }
}

/// A request for a lock ended without one, and left a notice that says so. Whatever locks later,
/// that is over once no screen shows the desktop, and not before.
// Mutation checks: leave it to the next request; go by the lock, or by what is signalled.
#[test]
fn a_lock_takes_back_what_an_earlier_request_has_said() {
    let Some(login) = Login::new() else {
        eprintln!("{SKIP_MARKER} no dbus-daemon");
        return;
    };
    let is_locked = Arc::new(AtomicBool::new(true));
    let closed = Arc::new(Mutex::new(Vec::new()));
    let path = "/org/freedesktop/Notifications";
    let served = login.conn.serve_at(path, Closes(Arc::clone(&closed)));
    assert!(served.expect("serve"));
    let path = icedtea_contract::COMPOSITOR_PATH;
    let served = login.conn.serve_at(path, Locking(Arc::clone(&is_locked)));
    assert!(served.expect("serve"));
    for name in [
        "org.freedesktop.Notifications",
        icedtea_contract::COMPOSITOR_BUS_NAME,
    ] {
        login.conn.request_name(name).expect("a name");
    }
    let notice = login.dir.path().join("icedtea-session-notice");
    let owner = login.conn.unique_name().expect("a name");
    std::fs::write(&notice, format!("{owner} 4")).expect("write");
    let daemon = login.start();
    wait_for("end of the notice", || {
        !closed.lock().expect("lock").is_empty()
    });
    assert_eq!(std::mem::take(&mut *closed.lock().expect("lock")), [4]);
    drop(daemon);
    is_locked.store(false, Ordering::SeqCst);
    std::fs::write(&notice, format!("{owner} 5")).expect("write");
    let before = login.inhibits();
    let _daemon = login.start();
    wait_for("inhibitors", || login.inhibits() == before + 2);
    // It may not hear of the first ones yet.
    let mut seq = 0_u64;
    let mut changed = |is_locked: bool| {
        seq += 1;
        let path = icedtea_contract::COMPOSITOR_PATH;
        let iface = icedtea_contract::COMPOSITOR_IFACE;
        let news = (seq, is_locked);
        let sent = login
            .conn
            .emit_signal(None::<&str>, path, iface, "SessionLockChanged", &news);
        sent.expect("emit");
    };
    for i in 0..20 {
        changed(i % 2 == 0);
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(closed.lock().expect("lock").is_empty(), "it is not locked");
    is_locked.store(true, Ordering::SeqCst);
    wait_for("end of the notice", || {
        changed(true);
        !closed.lock().expect("lock").is_empty()
    });
    assert_eq!(closed.lock().expect("lock")[0], 5);
    wait_for("end of the record", || {
        std::fs::read_to_string(&notice).expect("read").is_empty()
    });
}
