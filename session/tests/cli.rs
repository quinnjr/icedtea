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
use icedtea_session::wm_client::{RecordingWm, WmCall, WmClient};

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

/// What it was told to do: a title to show, or one to take away.
struct Notifications(Arc<Mutex<Vec<String>>>);

const GONE: &str = "it is taken away";
const NOTIFICATION: u32 = 7;

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Notifications {
    #[allow(clippy::too_many_arguments, reason = "the protocol's")]
    fn notify(
        &self,
        _app: String,
        replaces: u32,
        _icon: String,
        title: String,
        _text: String,
        _actions: Vec<String>,
        _hints: std::collections::HashMap<String, zbus::zvariant::OwnedValue>,
        _timeout: i32,
    ) -> u32 {
        let mut shown = self.0.lock().expect("not poisoned");
        assert!(replaces == 0 || replaces == NOTIFICATION, "{replaces}");
        shown.push(match replaces {
            0 => title,
            _ => format!("instead: {title}"),
        });
        NOTIFICATION
    }

    fn close_notification(&self, id: u32) {
        assert_eq!(id, NOTIFICATION);
        self.0.lock().expect("not poisoned").push(GONE.to_string());
    }
}

/// What there is besides the session daemon: whether it is locked, and what is shown.
struct Desktop {
    bus: support::PrivateBus,
    is_locked: Arc<AtomicBool>,
    shown: Arc<Mutex<Vec<String>>>,
    runtime_dir: tempfile::TempDir,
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
            runtime_dir: tempfile::tempdir().expect("a directory"),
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

    /// `icedtea-session <what>` in this session.
    fn ask(&self, what: &str) -> Command {
        let mut ask = Command::new(env!("CARGO_BIN_EXE_icedtea-session"));
        ask.arg(what)
            .env("DBUS_SESSION_BUS_ADDRESS", &self.bus.address)
            .env("XDG_RUNTIME_DIR", self.runtime_dir.path())
            .stderr(std::process::Stdio::piped());
        ask
    }

    /// What was shown since the last time.
    fn shown(&self) -> Vec<String> {
        std::mem::take(&mut *self.shown.lock().expect("not poisoned"))
    }
}

/// Wait for `is_so`.
fn wait_for(what: &str, mut is_so: impl FnMut() -> bool) {
    let start = Instant::now();
    while !is_so() {
        assert!(start.elapsed() < Duration::from_secs(20), "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// What the real daemon has instead of a compositor. It holds the daemon up for as long as
/// `hangs`, and a lock that logind was asked for has come by the next look.
struct Screen {
    hangs: Arc<AtomicBool>,
    is_locked: Arc<AtomicBool>,
    logind: Arc<RecordingLogind>,
    locks: AtomicU32,
}

impl WmClient for Screen {
    fn is_locked(&self) -> bool {
        while self.hangs.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let locks = count(&self.logind, &LogindCall::Lock);
        if self.locks.swap(locks, Ordering::SeqCst) != locks {
            self.is_locked.store(true, Ordering::SeqCst);
        }
        self.is_locked.load(Ordering::SeqCst)
    }

    fn quit(&self) -> bool {
        false
    }
}

fn count(logind: &RecordingLogind, call: &LogindCall) -> u32 {
    let calls = logind.calls();
    u32::try_from(calls.iter().filter(|one| *one == call).count()).expect("a few")
}

/// The daemon is silent for longer than the user can wait. They are told so, once, and once the
/// daemon goes on the lock comes, also once: it asks the bus who called, which has to be there
/// still. None comes from a key that was pressed meanwhile when the user has unlocked again.
// Mutation checks: end when the user is told; let each key ask the daemon; leave what the user
// was told; keep others from asking after the answer.
#[test]
fn a_lock_comes_once_however_late_the_daemon_answers() {
    let Some(desktop) = Desktop::new() else {
        return;
    };
    let logind = Arc::new(RecordingLogind::new("/session"));
    let hangs = Arc::new(AtomicBool::new(true));
    let screen = Screen {
        hangs: Arc::clone(&hangs),
        is_locked: Arc::clone(&desktop.is_locked),
        logind: Arc::clone(&logind),
        locks: AtomicU32::new(0),
    };
    let address = desktop.bus.address.as_str();
    let _daemon = service::spawn_on_bus(logind.clone(), Arc::new(screen), address);
    let client = zbus::blocking::connection::Builder::address(address)
        .and_then(|b| b.method_timeout(Duration::from_millis(200)).build())
        .expect("a client");
    let iface = Some(SESSION_IFACE);
    let held = client.call_method(Some(SESSION_BUS_NAME), SESSION_PATH, iface, "IsLocked", &());
    held.expect_err("it hangs");

    let mut lock = desktop.ask("lock").spawn().expect("run it");
    let mut suspend = desktop.ask("suspend").spawn().expect("run it");
    let may_not_be = Trouble::NoAnswer.title();
    let mut shown = Vec::new();
    wait_for("the user is not told", || {
        shown.extend(desktop.shown());
        !shown.is_empty()
    });
    assert_eq!(shown, [may_not_be]);
    for what in ["lock", "lock", "suspend"] {
        let start = Instant::now();
        let status = desktop.ask(what).status().expect("run it");
        assert_eq!(status.code(), Some(i32::from(SESSION_CLI_NO_ANSWER)));
        assert!(start.elapsed() < Duration::from_secs(4), "it waits as well");
    }
    for asks in [&mut lock, &mut suspend] {
        assert!(asks.try_wait().expect("its state").is_none(), "it has left");
    }
    assert_eq!(logind.calls(), []);

    hangs.store(false, Ordering::SeqCst);
    for asks in [&mut lock, &mut suspend] {
        assert!(asks.wait().expect("it ends").success());
    }
    assert_eq!(desktop.shown(), [GONE]);
    desktop.is_locked.store(false, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(count(&logind, &LogindCall::Lock), 1);
    assert_eq!(count(&logind, &LogindCall::Suspend), 1);
    // The next one is a new one.
    assert!(desktop.ask("lock").status().expect("run it").success());
    assert_eq!(count(&logind, &LogindCall::Lock), 2);
}

/// Somebody else locks: at once, or while the user is told that it may not be.
// Mutation checks: do not ask the compositor; ask it only once; leave what the user was told.
#[test]
fn a_lock_that_is_there_is_not_waited_for() {
    let Some(desktop) = Desktop::new() else {
        return;
    };
    let asked = Arc::new(AtomicU32::new(0));
    let _daemon = desktop.daemon(&asked);
    for is_late in [false, true] {
        desktop.is_locked.store(!is_late, Ordering::SeqCst);
        let mut lock = desktop.ask("lock").spawn().expect("run it");
        let mut shown = Vec::new();
        if is_late {
            wait_for("the user is not told", || {
                shown.extend(desktop.shown());
                !shown.is_empty()
            });
            desktop.is_locked.store(true, Ordering::SeqCst);
        }
        wait_for("it goes on", || {
            lock.try_wait().expect("its state").is_some()
        });
        assert!(lock.wait().expect("its end").success());
        shown.extend(desktop.shown());
        let says = [Trouble::NoAnswer.title(), GONE];
        assert_eq!(shown, says[..if is_late { 2 } else { 0 }]);
        assert_eq!(asked.swap(0, Ordering::SeqCst), 1, "it is asked once");
    }
}

/// The daemon ends with the request, at once or after the user was told that it is silent.
// Mutation checks: go on waiting; say nothing new; show another one next to the first.
#[test]
fn a_lock_fails_when_the_daemon_ends_with_the_request() {
    let Some(desktop) = Desktop::new() else {
        return;
    };
    for is_late in [false, true] {
        let asked = Arc::new(AtomicU32::new(0));
        let daemon = desktop.daemon(&asked);
        let lock = desktop.ask("lock").spawn().expect("run it");
        wait_for("not asked", || asked.load(Ordering::SeqCst) == 1);
        if is_late {
            wait_for("the user is not told", || !desktop.shown().is_empty());
        }
        daemon.close().expect("it ends");
        let output = lock.wait_with_output().expect("it ends");
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let title = Trouble::NoDaemon.title();
        let says = match is_late {
            true => format!("instead: {title}"),
            false => title.to_string(),
        };
        assert_eq!(desktop.shown(), [says]);
    }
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
        let status = desktop.ask("lock").status().expect("run it");
        assert_eq!(status.code(), Some(i32::from(!locked)), "{status}");
        let title = Trouble::NoDaemon.title().to_string();
        assert_eq!(desktop.shown(), Vec::from_iter((!locked).then_some(title)));
    }
    desktop.is_locked.store(false, Ordering::SeqCst);
    assert_eq!(
        desktop.ask("suspend").status().expect("run it").code(),
        Some(1)
    );
    assert_eq!(desktop.shown(), Vec::<String>::new());
}
