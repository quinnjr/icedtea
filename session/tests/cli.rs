//! `icedtea-session` CLI: every subcommand calls exactly one
//! `org.icedtea.Session` method and exits. With no daemon on the session bus
//! the call must fail fast and non-zero, never panic.

mod support;

use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_contract::{COMPOSITOR_BUS_NAME, COMPOSITOR_PATH, SESSION_CLI_NO_ANSWER};
use icedtea_session::logind::{LogindCall, RecordingLogind};
use icedtea_session::notice::Trouble;
use icedtea_session::service::{self, SESSION_BUS_NAME, SESSION_IFACE, SESSION_PATH};
use icedtea_session::wm_client::{RecordingWm, WmCall};

/// Run the binary with the given argument against an unreachable session bus,
/// so the test exercises the "no daemon" path deterministically even on a
/// machine that is running a real desktop session.
fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_icedtea-session"))
        .args(args)
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/nonexistent/icedtea-session-test-bus",
        )
        .output()
        .expect("icedtea-session must launch")
}

/// Every subcommand reaches exactly one service method. The service runs
/// in-process with recording seams on a private bus, and a client on that bus
/// invokes each member in turn; the recorded call sequences must be exactly
/// one call per subcommand (`LogOut` → `Quit`).
#[test]
fn each_subcommand_reaches_exactly_one_service_call() {
    let Some(bus) = support::spawn() else {
        eprintln!(
            "{} each_subcommand_reaches_exactly_one_service_call — no dbus-daemon",
            support::SKIP_MARKER
        );
        return;
    };
    let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
    let wm = Arc::new(RecordingWm::new(true));
    let _service = service::spawn_on_bus(logind.clone(), wm.clone(), &bus.address)
        .expect("register the service on the private bus");

    let client = zbus::blocking::connection::Builder::address(bus.address.as_str())
        .expect("private bus address")
        .build()
        .expect("client connects to the private bus");
    let call = |member: &str| {
        client
            .call_method(
                Some(SESSION_BUS_NAME),
                SESSION_PATH,
                Some(SESSION_IFACE),
                member,
                &(),
            )
            .unwrap_or_else(|err| panic!("call {member} failed: {err}"));
    };

    call("Lock");
    call("Suspend");
    call("Hibernate");
    call("PowerOff");
    call("Reboot");
    call("LogOut");

    assert_eq!(
        logind.calls(),
        vec![
            LogindCall::Lock,
            LogindCall::Suspend,
            LogindCall::Hibernate,
            LogindCall::PowerOff,
            LogindCall::Reboot,
        ],
        "each power/lock subcommand reached logind exactly once"
    );
    assert_eq!(
        wm.calls(),
        vec![WmCall::IsLocked, WmCall::Quit],
        "Lock confirmed against the compositor; LogOut forwarded to Quit"
    );
}

#[test]
fn poweroff_without_a_daemon_exits_non_zero_without_panicking() {
    let out = run(&["poweroff"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "expected a non-zero exit; stderr={stderr}"
    );
    assert!(!stderr.contains("panicked"), "must not panic: {stderr}");
}

#[test]
fn every_subcommand_fails_cleanly_without_a_bus() {
    for arg in [
        "lock",
        "suspend",
        "hibernate",
        "poweroff",
        "reboot",
        "logout",
    ] {
        let out = run(&[arg]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{arg}: expected a non-zero exit");
        assert!(
            !stderr.contains("panicked"),
            "{arg}: must not panic: {stderr}"
        );
    }
}

#[test]
fn an_unknown_subcommand_exits_non_zero_without_panicking() {
    let out = run(&["frobnicate"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "expected a non-zero exit");
    assert!(!stderr.contains("panicked"), "must not panic: {stderr}");
}

/// A daemon that has the request and does not answer.
struct Hangs(Arc<AtomicU32>);

#[zbus::interface(name = "org.icedtea.Session")]
impl Hangs {
    async fn lock(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
        std::future::pending::<()>().await;
    }
}

struct Compositor(Arc<AtomicBool>);

#[zbus::interface(name = "org.icedtea.Compositor")]
impl Compositor {
    fn is_locked(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// The titles it was told to show.
struct Notifications(Arc<Mutex<Vec<String>>>);

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Notifications {
    #[allow(clippy::too_many_arguments, reason = "the protocol's")]
    fn notify(
        &self,
        _app: String,
        _replaces: u32,
        _icon: String,
        title: String,
        _text: String,
        _actions: Vec<String>,
        _hints: std::collections::HashMap<String, zbus::zvariant::OwnedValue>,
        _timeout: i32,
    ) -> u32 {
        self.0.lock().expect("not poisoned").push(title);
        1
    }
}

/// What there is besides the session daemon: whether it is locked, and what is shown.
struct Desktop {
    bus: support::PrivateBus,
    is_locked: Arc<AtomicBool>,
    shown: Arc<Mutex<Vec<String>>>,
    _served: zbus::blocking::Connection,
}

impl Desktop {
    fn new() -> Option<Self> {
        let Some(bus) = support::spawn() else {
            eprintln!("{} no dbus-daemon", support::SKIP_MARKER);
            return None;
        };
        let is_locked = Arc::new(AtomicBool::new(false));
        let shown = Arc::new(Mutex::new(Vec::new()));
        let served = zbus::blocking::connection::Builder::address(bus.address.as_str())
            .and_then(|b| b.serve_at(COMPOSITOR_PATH, Compositor(Arc::clone(&is_locked))))
            .and_then(|b| {
                let shown = Notifications(Arc::clone(&shown));
                b.serve_at("/org/freedesktop/Notifications", shown)
            })
            .and_then(|b| b.name(COMPOSITOR_BUS_NAME))
            .and_then(|b| b.name("org.freedesktop.Notifications"))
            .and_then(|b| b.build())
            .expect("a desktop");
        Some(Self {
            bus,
            is_locked,
            shown,
            _served: served,
        })
    }

    /// A session daemon that hangs.
    fn daemon(&self, asked: &Arc<AtomicU32>) -> zbus::blocking::Connection {
        zbus::blocking::connection::Builder::address(self.bus.address.as_str())
            .and_then(|b| b.serve_at(SESSION_PATH, Hangs(Arc::clone(asked))))
            .and_then(|b| b.name(SESSION_BUS_NAME))
            .and_then(|b| b.build())
            .expect("a daemon")
    }

    fn lock(&self) -> Command {
        let mut lock = Command::new(env!("CARGO_BIN_EXE_icedtea-session"));
        lock.arg("lock")
            .env("DBUS_SESSION_BUS_ADDRESS", &self.bus.address)
            .stderr(std::process::Stdio::piped());
        lock
    }

    /// What was shown since the last time.
    fn shown(&self) -> Vec<String> {
        std::mem::take(&mut *self.shown.lock().expect("not poisoned"))
    }
}

/// It ends, says that it is not known, and asks for the lock only once. If the screen is locked
/// after all, that is what it says.
// Mutation checks: no limit; exit 0; ask again; do not ask the compositor; tell nobody.
#[test]
fn a_lock_that_the_daemon_does_not_answer_is_not_waited_for_for_ever() {
    let Some(desktop) = Desktop::new() else {
        return;
    };
    let asked = Arc::new(AtomicU32::new(0));
    let _daemon = desktop.daemon(&asked);
    for locked in [false, true] {
        desktop.is_locked.store(locked, Ordering::SeqCst);
        let start = Instant::now();
        let output = desktop.lock().output().expect("run it");
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "it was waited for"
        );
        assert_eq!(asked.swap(0, Ordering::SeqCst), 1, "it is asked once");
        let code = if locked { 0 } else { SESSION_CLI_NO_ANSWER };
        assert_eq!(output.status.code(), Some(i32::from(code)), "{output:?}");
        let said = String::from_utf8_lossy(&output.stderr);
        assert_eq!(said.contains("not known to be locked"), !locked, "{said}");
        let shown = desktop.shown();
        assert_eq!(shown.len(), usize::from(!locked), "{shown:?}");
    }
}

/// The daemon has the request, and is gone before it answers: it may have seen to that.
// Mutation check: take it for a refusal.
#[test]
fn a_daemon_that_ends_with_the_request_may_have_locked() {
    let Some(desktop) = Desktop::new() else {
        return;
    };
    let asked = Arc::new(AtomicU32::new(0));
    let daemon = desktop.daemon(&asked);
    let start = Instant::now();
    let lock = desktop.lock().spawn().expect("run it");
    while asked.load(Ordering::SeqCst) == 0 {
        assert!(start.elapsed() < Duration::from_secs(20), "not asked");
        std::thread::sleep(Duration::from_millis(5));
    }
    daemon.close().expect("it ends");
    let output = lock.wait_with_output().expect("it ends");
    let code = i32::from(SESSION_CLI_NO_ANSWER);
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    assert_eq!(desktop.shown(), [Trouble::NoAnswer.title()]);
}

/// Nobody has the request then, and the user is told that it is not locked, unless it is.
// Mutation checks: tell nobody; say that it may still lock; do not ask the compositor; tell of
// other requests as well.
#[test]
fn a_lock_without_a_daemon_tells_the_user() {
    let Some(desktop) = Desktop::new() else {
        return;
    };
    for locked in [false, true] {
        desktop.is_locked.store(locked, Ordering::SeqCst);
        let status = desktop.lock().status().expect("run it");
        assert_eq!(status.code(), Some(i32::from(!locked)), "{status}");
        let title = Trouble::NoDaemon.title().to_string();
        assert_eq!(desktop.shown(), Vec::from_iter((!locked).then_some(title)));
    }
    desktop.is_locked.store(false, Ordering::SeqCst);
    let mut other = Command::new(env!("CARGO_BIN_EXE_icedtea-session"));
    other
        .arg("suspend")
        .env("DBUS_SESSION_BUS_ADDRESS", &desktop.bus.address);
    assert_eq!(other.status().expect("run it").code(), Some(1));
    assert_eq!(desktop.shown(), Vec::<String>::new());
}
