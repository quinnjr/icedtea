//! There is one session daemon: a second one leaves the locking to the first. But a
//! program that only takes its name does not end the locking.

use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use zbus::blocking::Connection;
use zbus::zvariant::{OwnedFd, OwnedObjectPath, OwnedValue};

mod support;

use support::{PrivateBus, SKIP_MARKER, spawn};

const LOGIND_PATH: &str = "/org/freedesktop/login1";
const SESSION_PATH: &str = "/org/freedesktop/login1/session/c1";

/// logind, which notes what is inhibited, and may have someone lock at that very
/// moment.
#[derive(Default, Clone)]
struct Logind(Arc<Mutex<Vec<String>>>, Arc<AtomicBool>);

#[zbus::interface(name = "org.freedesktop.login1.Manager")]
impl Logind {
    fn get_session(&self, _id: &str) -> OwnedObjectPath {
        SESSION_PATH.try_into().expect("a path")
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

/// The notification daemon, which notes the titles.
#[derive(Default, Clone)]
struct Notifications(Arc<Mutex<Vec<String>>>);

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Notifications {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        _app: &str,
        _replaces: u32,
        _icon: &str,
        summary: &str,
        _body: &str,
        _actions: Vec<String>,
        _hints: std::collections::HashMap<String, OwnedValue>,
        _timeout: i32,
    ) -> u32 {
        self.0.lock().expect("lock").push(summary.to_string());
        1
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
        let conn = zbus::blocking::connection::Builder::address(bus.address.as_str())
            .and_then(|builder| builder.serve_at(LOGIND_PATH, inhibited.clone()))
            .and_then(|builder| builder.name("org.freedesktop.login1"))
            .and_then(|builder| builder.build())
            .expect("a fake logind");
        Some(Self {
            bus,
            conn,
            inhibited,
            dir: tempfile::tempdir().expect("tempdir"),
        })
    }

    fn start(&self) -> Daemon {
        let daemon = Command::new(env!("CARGO_BIN_EXE_icedtea-session"))
            .env("DBUS_SESSION_BUS_ADDRESS", &self.bus.address)
            .env("DBUS_SYSTEM_BUS_ADDRESS", &self.bus.address)
            .env("XDG_SESSION_ID", "c1")
            .env("XDG_RUNTIME_DIR", self.dir.path())
            .env("ICEDTEA_REGISTRY_DB", self.dir.path().join("registry.redb"))
            .env_remove("WAYLAND_DISPLAY")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the daemon");
        Daemon(daemon)
    }

    fn notifications(&self) -> Notifications {
        let told = Notifications::default();
        let path = "/org/freedesktop/Notifications";
        let served = self.conn.object_server().at(path, told.clone());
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
    let bus = zbus::blocking::fdo::DBusProxy::new(&login.conn).expect("the bus");
    wait_for("owner of the name", || {
        bus.name_has_owner(name.try_into().expect("a name"))
            .expect("an answer")
    });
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
