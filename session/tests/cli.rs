//! `icedtea-session` CLI: every subcommand calls exactly one
//! `org.icedtea.Session` method and exits. With no daemon on the session bus
//! the call must fail fast and non-zero, never panic.

mod support;

use std::io::BufRead as _;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_contract::{
    COMPOSITOR_BUS_NAME, COMPOSITOR_PATH, Expiry, SESSION_CLI_ANSWER, SESSION_CLI_EARLIER,
    SESSION_CLI_GAVE_UP, SESSION_CLI_NO_ANSWER,
};
use icedtea_session::logind::{Logind, LogindCall, PowerAction, RecordingLogind};
use icedtea_session::notice::NOT_LOCKED;
use icedtea_session::service::{self, PowerError, SESSION_BUS_NAME, SESSION_IFACE, SESSION_PATH};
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
/// one call per subcommand. `logout` is the compositor's.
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

    let client = icedtea_bus::connect(zbus::connection::Builder::address(bus.address.as_str()))
        .expect("client connects to the private bus");
    let (name, iface) = (Some(SESSION_BUS_NAME), Some(SESSION_IFACE));
    let locked = client.call_method(name, SESSION_PATH, iface, "Lock", &());
    locked.expect("it is locked");
    assert_eq!(logind.calls(), [LogindCall::Lock]);
    assert_eq!(wm.calls(), [WmCall::IsLocked]);
    let actions = [
        PowerAction::Suspend,
        PowerAction::Hibernate,
        PowerAction::PowerOff,
        PowerAction::Reboot,
    ];
    for action in actions {
        let member = action.member();
        // As a caller from before the expiry, whose request could come late.
        let old = client.call_method(name, SESSION_PATH, iface, member, &());
        assert!(old.is_err(), "{member}");
        let until = Expiry::of_now();
        let done = client.call_method(name, SESSION_PATH, iface, member, &until);
        done.unwrap_or_else(|err| panic!("call {member} failed: {err}"));
    }
    let calls = logind.calls();
    assert_eq!(calls[1..], actions.map(LogindCall::Power));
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

/// A daemon that takes no request, or fails with it.
struct Refuses(bool);

#[zbus::interface(name = "org.icedtea.Session")]
impl Refuses {
    fn lock(&self) -> zbus::fdo::Result<()> {
        Err(match self.0 {
            true => zbus::fdo::Error::Failed("logind does not".to_string()),
            false => zbus::fdo::Error::AccessDenied("who are you".to_string()),
        })
    }
}

struct Compositor(Arc<AtomicBool>);

#[zbus::interface(name = "org.icedtea.Compositor")]
impl Compositor {
    fn is_locked(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    /// It never gets to that.
    async fn quit(&self, _until: Expiry) {
        std::future::pending::<()>().await;
    }
}

/// A daemon that could not have the machine suspended in time, or does not know.
struct TooLate(bool);

#[zbus::interface(name = "org.icedtea.Session")]
impl TooLate {
    fn suspend(&self, until: Expiry) -> Result<(), PowerError> {
        assert!(until.left().is_some(), "it is over at once");
        let why = "logind is slow".to_string();
        Err(match self.0 {
            true => zbus::fdo::Error::TimedOut(why).into(),
            false => PowerError::NoAnswer(why),
        })
    }
}

/// What it was told to do: a title to show, or one to take away.
struct Notifications(Arc<Mutex<Vec<String>>>, Arc<Mutex<String>>, Duration);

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
        text: String,
        _actions: Vec<String>,
        _hints: std::collections::HashMap<String, zbus::OwnedVariant>,
        _timeout: i32,
    ) -> u32 {
        let mut shown = self.0.lock().expect("not poisoned");
        assert!(replaces == 0 || replaces == NOTIFICATION, "{replaces}");
        shown.push(match replaces {
            0 => title,
            _ => format!("instead: {title}"),
        });
        *self.1.lock().expect("not poisoned") = text;
        drop(shown);
        std::thread::sleep(self.2);
        NOTIFICATION
    }

    fn close_notification(&self, id: u32) {
        assert_eq!(id, NOTIFICATION);
        self.0.lock().expect("not poisoned").push(GONE.to_string());
        std::thread::sleep(self.2);
    }
}

/// What there is besides the session daemon: whether it is locked, and what is shown.
struct Desktop {
    bus: support::PrivateBus,
    is_locked: Arc<AtomicBool>,
    shown: Arc<Mutex<Vec<String>>>,
    /// What the last one says below its title.
    text: Arc<Mutex<String>>,
    runtime_dir: tempfile::TempDir,
    served: icedtea_bus::Connection,
}

impl Desktop {
    fn new() -> Option<Self> {
        Self::with_slow_notifications(Duration::ZERO)
    }

    fn with_slow_notifications(delay: Duration) -> Option<Self> {
        let Some(bus) = support::spawn() else {
            eprintln!("{} no dbus-daemon", support::SKIP_MARKER);
            return None;
        };
        let is_locked = Arc::new(AtomicBool::new(false));
        let shown = Arc::new(Mutex::new(Vec::new()));
        let text = Arc::new(Mutex::new(String::new()));
        let served = icedtea_bus::connect(
            zbus::connection::Builder::address(bus.address.as_str())
                .serve_at(COMPOSITOR_PATH, Compositor(Arc::clone(&is_locked)))
                .serve_at(
                    "/org/freedesktop/Notifications",
                    Notifications(Arc::clone(&shown), Arc::clone(&text), delay),
                )
                .name(COMPOSITOR_BUS_NAME)
                .name("org.freedesktop.Notifications"),
        )
        .expect("a desktop");
        Some(Self {
            bus,
            is_locked,
            shown,
            text,
            runtime_dir: tempfile::tempdir().expect("a directory"),
            served,
        })
    }

    /// A session daemon that hangs.
    fn daemon(&self, asked: &Arc<AtomicU32>) -> icedtea_bus::Connection {
        self.serve(Hangs(Arc::clone(asked)))
    }

    fn serve(&self, daemon: impl zbus::object_server::Interface) -> icedtea_bus::Connection {
        icedtea_bus::connect(
            zbus::connection::Builder::address(self.bus.address.as_str())
                .serve_at(SESSION_PATH, daemon)
                .name(SESSION_BUS_NAME),
        )
        .expect("a daemon")
    }

    /// The real daemon, which hangs until it is told otherwise, and what it asks of logind.
    fn real_daemon_that_hangs(
        &self,
    ) -> (
        Arc<RecordingLogind>,
        Arc<AtomicBool>,
        icedtea_bus::Connection,
    ) {
        let logind = Arc::new(RecordingLogind::new("/session"));
        let hangs = Arc::new(AtomicBool::new(true));
        let screen = Screen {
            hangs: Arc::clone(&hangs),
            is_locked: Arc::clone(&self.is_locked),
            logind: Arc::clone(&logind),
            locks: AtomicU32::new(0),
        };
        let address = self.bus.address.as_str();
        let daemon = service::spawn_on_bus(logind.clone(), Arc::new(screen), address);
        let daemon = daemon.expect("a daemon");
        let stuck = Stuck(Arc::clone(&hangs));
        daemon.serve_at("/stuck", stuck).expect("serve");
        let client = icedtea_bus::connect(
            zbus::connection::Builder::address(address).method_timeout(Duration::from_millis(200)),
        )
        .expect("a client");
        let (name, iface) = (Some(SESSION_BUS_NAME), Some("org.icedtea.Stuck"));
        let held = client.call_method(name, "/stuck", iface, "Hang", &());
        held.expect_err("it hangs");
        (logind, hangs, daemon)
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

    /// The same once there are `count`: who asked does not wait until they are shown.
    fn told(&self, count: usize) -> Vec<String> {
        let shown = || self.shown.lock().expect("not poisoned").len();
        wait_for("the user is not told", || shown() >= count);
        self.shown()
    }
}

/// Holds up the one thread of its connection, as when all of the daemon is stopped.
struct Stuck(Arc<AtomicBool>);

#[zbus::interface(name = "org.icedtea.Stuck")]
impl Stuck {
    fn hang(&self) {
        while self.0.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// logind or the compositor lets one call wait, and not the others: a lock is taken all the
/// same, and what a key press or the menu asks for. Two power actions do not go on at once.
// Mutation checks: do the work of any of them where they are served; let both go on.
#[test]
fn no_call_waits_for_what_another_one_waits_for() {
    struct Slow(Arc<RecordingLogind>, Arc<AtomicBool>);
    impl Logind for Slow {
        fn session_path(&self) -> zbus::OwnedObjectPath {
            self.0.session_path()
        }
        fn inhibit(
            &self,
            what: &str,
            why: &str,
            mode: icedtea_session::logind::InhibitMode,
        ) -> std::io::Result<std::os::fd::OwnedFd> {
            self.0.inhibit(what, why, mode)
        }
        fn lock(&self) -> std::io::Result<()> {
            self.0.lock()
        }
        fn unlock(&self) -> std::io::Result<()> {
            self.0.unlock()
        }
        fn power(&self, action: PowerAction, until: Expiry) -> std::io::Result<()> {
            self.0.power(action, until)?;
            while self.1.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        }
    }
    let Some(desktop) = Desktop::new() else {
        return;
    };
    let logind = Arc::new(RecordingLogind::new("/session"));
    let hangs = Arc::new(AtomicBool::new(true));
    let screen = Screen {
        hangs: Arc::default(),
        is_locked: Arc::clone(&desktop.is_locked),
        logind: Arc::clone(&logind),
        locks: AtomicU32::new(0),
    };
    let slow = Slow(Arc::clone(&logind), Arc::clone(&hangs));
    let address = desktop.bus.address.as_str();
    let _daemon = service::spawn_on_bus(Arc::new(slow), Arc::new(screen), address);
    let suspended = LogindCall::Power(PowerAction::Suspend);
    let rebooted = LogindCall::Power(PowerAction::Reboot);

    let mut suspend = desktop.ask("suspend").spawn().expect("run it");
    wait_for("logind is not asked", || count(&logind, &suspended) == 1);
    let mut reboot = desktop.ask("reboot").spawn().expect("run it");
    let start = Instant::now();
    let lock = desktop.ask("lock").status().expect("run it");
    assert!(lock.success() && start.elapsed() < Duration::from_secs(4));
    assert!(desktop.is_locked.load(Ordering::SeqCst));
    assert_eq!(count(&logind, &rebooted), 0);
    hangs.store(false, Ordering::SeqCst);
    for asks in [&mut suspend, &mut reboot] {
        assert!(asks.wait().expect("it ends").success());
    }
    assert_eq!(count(&logind, &rebooted), 1);

    // The compositor hangs, for a lock as well as for who only asks.
    let screen = Screen {
        hangs: Arc::clone(&hangs),
        is_locked: Arc::default(),
        logind: Arc::clone(&logind),
        locks: AtomicU32::new(0),
    };
    let bus = support::spawn().expect("another bus");
    let _daemon = service::spawn_on_bus(logind.clone(), Arc::new(screen), &bus.address);
    hangs.store(true, Ordering::SeqCst);
    let (before, start) = (count(&logind, &suspended), Instant::now());
    let client = || {
        let bus = zbus::connection::Builder::address(bus.address.as_str());
        icedtea_bus::connect(bus.method_timeout(Duration::from_secs(10))).expect("a client")
    };
    let locks = count(&logind, &LogindCall::Lock);
    let waits = ["IsLocked", "Lock"].map(|member| {
        let client = client();
        std::thread::spawn(move || {
            let (name, iface) = (Some(SESSION_BUS_NAME), Some(SESSION_IFACE));
            let _ = client.call_method(name, SESSION_PATH, iface, member, &());
        })
    });
    wait_for("the lock is not taken", || {
        count(&logind, &LogindCall::Lock) > locks
    });
    let (name, iface) = (Some(SESSION_BUS_NAME), Some(SESSION_IFACE));
    let until = Expiry::of_now();
    let done = client().call_method(name, SESSION_PATH, iface, "Suspend", &until);
    done.expect("suspended");
    assert_eq!(count(&logind, &suspended), before + 1);
    assert!(start.elapsed() < Duration::from_secs(8), "it waited");
    hangs.store(false, Ordering::SeqCst);
    for waits in waits {
        waits.join().expect("it ends");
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
}

fn count(logind: &RecordingLogind, call: &LogindCall) -> u32 {
    let calls = logind.calls();
    u32::try_from(calls.iter().filter(|one| *one == call).count()).expect("a few")
}

/// The daemon is silent for longer than the user can wait. They are told so, once, and once the
/// daemon goes on the lock comes, also once: it asks the bus who called, which has to be there
/// still. None comes from a key that was pressed meanwhile when the user has unlocked again.
// Mutation checks: end when the user is told; let each key ask the daemon; leave what the user
// was told; keep others from asking after the answer; make a client for each look.
#[test]
fn a_lock_comes_once_however_late_the_daemon_answers() {
    let Some(desktop) = Desktop::new() else {
        return;
    };
    let (logind, hangs, _daemon) = desktop.real_daemon_that_hangs();

    let mut lock = desktop.ask("lock");
    lock.stdout(std::process::Stdio::piped());
    let mut lock = lock.spawn().expect("run it");
    let mut suspend = desktop.ask("suspend").spawn().expect("run it");
    let mut shown = Vec::new();
    wait_for("the user is not told", || {
        shown.extend(desktop.shown());
        !shown.is_empty()
    });
    assert_eq!(shown, [NOT_LOCKED]);
    for what in ["lock", "lock", "suspend"] {
        let start = Instant::now();
        let output = desktop.ask(what).output().expect("run it");
        assert_eq!(output.status.code(), Some(i32::from(SESSION_CLI_EARLIER)));
        let said = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(
            said,
            format!("{SESSION_CLI_ANSWER}{SESSION_CLI_EARLIER} \n")
        );
        assert!(start.elapsed() < Duration::from_secs(4), "it waits as well");
    }
    for asks in [&mut lock, &mut suspend] {
        assert!(asks.try_wait().expect("its state").is_none(), "it has left");
    }
    assert_eq!(logind.calls(), []);
    // It looks a few times whether somebody else locks.
    std::thread::sleep(Duration::from_millis(2500));

    hangs.store(false, Ordering::SeqCst);
    for asks in [&mut lock, &mut suspend] {
        assert!(asks.wait().expect("it ends").success());
    }
    assert_eq!(desktop.shown(), [GONE]);
    let mut log = String::new();
    let mut stdout = lock.stdout.take().expect("its log");
    std::io::Read::read_to_string(&mut stdout, &mut log).expect("read");
    assert_eq!(log.matches("contract").count(), 1, "{log}");
    desktop.is_locked.store(false, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(count(&logind, &LogindCall::Lock), 1);
    assert_eq!(count(&logind, &LogindCall::Power(PowerAction::Suspend)), 1);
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
        let says = [NOT_LOCKED, GONE];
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
        // The first one is still there when the next request is made.
        let says = match is_late {
            true => format!("instead: {NOT_LOCKED}"),
            false => NOT_LOCKED.to_string(),
        };
        assert_eq!(desktop.shown(), [says]);
    }
}

/// Nobody expects the machine to go off long after they asked for that. What the daemon did not
/// get to in time it refuses, and the user knows.
// Mutation checks: do not look at the expiry in the daemon; wait as for a lock; say nothing.
#[test]
fn a_power_action_is_not_done_long_after_it_was_asked_for() {
    let Some(desktop) = Desktop::new() else {
        return;
    };
    let (logind, hangs, _daemon) = desktop.real_daemon_that_hangs();

    let start = Instant::now();
    let asks = ["suspend", "poweroff", "reboot", "hibernate", "logout"];
    let asks = asks.map(|what| desktop.ask(what).spawn().expect("run it"));
    for mut ask in asks {
        let status = ask.wait().expect("it ends");
        assert_eq!(status.code(), Some(i32::from(SESSION_CLI_GAVE_UP)));
    }
    assert!(start.elapsed() < Duration::from_secs(45));
    let mut shown = desktop.told(5);
    shown.sort();
    let said = ["Hibernate", "Log out", "Restart", "Shut down", "Suspend"];
    assert_eq!(shown, said.map(|what| format!("{what} was given up")));
    // The user knows, so the daemon has nothing to say of it after a crash.
    let word = desktop.runtime_dir.path().join("icedtea-session-Quit.lock");
    assert!(std::fs::read(word).expect("its file").is_empty());

    hangs.store(false, Ordering::SeqCst);
    // It is done after those before it.
    assert!(desktop.ask("suspend").status().expect("run it").success());
    assert_eq!(logind.calls(), [LogindCall::Power(PowerAction::Suspend)]);
}

/// Only what does not happen any more is given up. The user is told of the other as well.
// Mutation checks: take one for the other; tell of one only.
#[test]
fn what_may_still_happen_is_not_given_up() {
    let Some(desktop) = Desktop::new() else {
        return;
    };
    for (is_over, code, says) in [
        (true, SESSION_CLI_GAVE_UP, vec!["Suspend was given up"]),
        (false, SESSION_CLI_NO_ANSWER, vec!["No answer to suspend"]),
    ] {
        let _daemon = desktop.serve(TooLate(is_over));
        let status = desktop.ask("suspend").status().expect("run it");
        assert_eq!(status.code(), Some(i32::from(code)));
        assert_eq!(desktop.told(1), says);
    }
}

/// Whoever was asked has ended with the request, and the bus says so. The daemon may have passed
/// it on. The compositor takes the session with it, which was asked for, unless it has crashed:
/// systemd knows, however long it takes until there is another one. The
/// user is told from here, whether there is a daemon or not.
// Mutation checks: say nothing; leave the word; take the one for the other; go by either of the
// two units, or by the name, alone; have an answer with the first look.
#[test]
fn what_becomes_of_a_request_when_whoever_was_asked_ends() {
    let Some(desktop) = Desktop::new() else {
        return;
    };
    let (asked, is_asked) = std::sync::mpsc::channel();
    let daemon = desktop.serve(Ends(Mutex::new(asked)));
    let mut ask = desktop.ask("suspend").spawn().expect("run it");
    is_asked
        .recv_timeout(Duration::from_secs(20))
        .expect("it asks");
    daemon.close().expect("it ends");
    let code = Some(i32::from(SESSION_CLI_NO_ANSWER));
    assert_eq!(ask.wait().expect("it ends").code(), code);
    assert_eq!(desktop.told(1), ["No answer to suspend"]);

    let name = COMPOSITOR_BUS_NAME;
    desktop.served.release_name(name).expect("it goes");
    let no_answer = SESSION_CLI_NO_ANSWER;
    // What the target and the compositor are for systemd some time after that has ended, if there
    // is a systemd, and whether there is another compositor by then.
    type Later = (u64, Option<(&'static str, &'static str)>, bool);
    let cases: [(&[Later], u8); 7] = [
        (&[(0, None, false)], 0),
        (&[(0, Some(("inactive", "success")), false)], 0),
        (
            &[
                (0, Some(("active", "success")), false),
                (700, Some(("inactive", "success")), false),
            ],
            0,
        ),
        // It has left something behind that takes its time to end.
        (&[(0, Some(("active", "core-dump")), false)], no_answer),
        (
            &[
                (0, Some(("active", "success")), false),
                (700, Some(("active", "signal")), false),
            ],
            no_answer,
        ),
        (&[(0, Some(("active", "success")), true)], no_answer),
        // It has crashed too often.
        (&[(0, Some(("inactive", "signal")), false)], 0),
    ];
    let (idle, _) = std::sync::mpsc::channel();
    let _daemon = desktop.serve(Ends(Mutex::new(idle)));
    for (later, code) in cases {
        let case = format!("{later:?}");
        let (asked, is_asked) = std::sync::mpsc::channel();
        let compositor = compositor(&desktop, EndsToo(Ends(Mutex::new(asked))));
        let units = Arc::new(Mutex::new(("active", "success")));
        let systemd = later[0].1.map(|_| systemd(&desktop, &units));
        let mut ask = desktop.ask("logout").spawn().expect("run it");
        is_asked
            .recv_timeout(Duration::from_secs(20))
            .expect("it asks");
        if let Some(is) = later[0].1 {
            *units.lock().expect("not poisoned") = is;
        }
        compositor.close().expect("it ends");
        for (after, is, is_back) in later {
            std::thread::sleep(Duration::from_millis(*after));
            if let Some(is) = is {
                *units.lock().expect("not poisoned") = *is;
            }
            if *is_back {
                desktop.served.request_name(name).expect("it is back");
            }
        }
        let start = Instant::now();
        assert_eq!(
            ask.wait().expect("it ends").code(),
            Some(code.into()),
            "{case}"
        );
        assert!(start.elapsed() < Duration::from_secs(3), "{case}");
        let shown = desktop.shown();
        let word = desktop.runtime_dir.path().join("icedtea-session-Quit.lock");
        let has_word = !std::fs::read(word).expect("its file").is_empty();
        if code == 0 {
            assert!(shown.is_empty() && has_word, "{case}: {shown:?}");
        } else {
            assert_eq!(shown, ["Could not log out"], "{case}");
            assert!(!has_word, "{case}: it is told twice");
        }
        if later.iter().any(|(.., is_back)| *is_back) {
            desktop.served.release_name(name).expect("it goes");
        }
        if let Some(systemd) = systemd {
            systemd.close().expect("it ends");
        }
    }
}

/// If nothing tells for long what becomes of the session, the logout counts as lost. The user is
/// told once there is somebody to show it.
// Mutation checks: take it for done; try once to tell them.
#[test]
fn a_logout_that_nobody_knows_of_is_lost() {
    const SHOWS: &str = "org.freedesktop.Notifications";
    let Some(desktop) = Desktop::new() else {
        return;
    };
    let name = COMPOSITOR_BUS_NAME;
    desktop.served.release_name(name).expect("it goes");
    desktop.served.release_name(SHOWS).expect("it goes");
    let (asked, is_asked) = std::sync::mpsc::channel();
    let compositor = compositor(&desktop, EndsToo(Ends(Mutex::new(asked))));
    let _systemd = systemd(&desktop, &Arc::new(Mutex::new(("active", "success"))));
    let mut ask = desktop.ask("logout").spawn().expect("run it");
    let is_asked = is_asked.recv_timeout(Duration::from_secs(20));
    is_asked.expect("it asks");
    compositor.close().expect("it ends");
    // It is known after 15 s, and tried for as long.
    std::thread::sleep(Duration::from_secs(17));
    desktop.served.request_name(SHOWS).expect("it is back");
    let status = ask.wait().expect("it ends");
    assert_eq!(status.code(), Some(i32::from(SESSION_CLI_NO_ANSWER)));
    assert_eq!(desktop.shown(), ["Could not log out"]);
}

/// The daemon looks at what the last one left each time that the screen says how it is. That is no
/// earlier request, and nothing that keeps the user from leaving.
// Mutation checks: take it for one; do not wait for it.
#[test]
fn a_logout_is_asked_for_while_the_daemon_reads_of_the_last_one() {
    let Some(desktop) = Desktop::new() else {
        return;
    };
    let name = COMPOSITOR_BUS_NAME;
    desktop.served.release_name(name).expect("it goes");
    let (asked, is_asked) = std::sync::mpsc::channel();
    let _compositor = compositor(&desktop, EndsToo(Ends(Mutex::new(asked))));
    let word = desktop.runtime_dir.path().join("icedtea-session-Quit.lock");
    let word = std::fs::File::create(word).expect("its file");
    word.lock_shared().expect("nobody has it");
    let mut ask = desktop.ask("logout").spawn().expect("run it");
    // Long enough for it to have asked, or to have given up.
    let asks = is_asked.recv_timeout(Duration::from_millis(500));
    assert!(asks.is_err(), "it takes the word from who reads it");
    assert!(ask.try_wait().expect("its state").is_none(), "it gave up");
    word.unlock().expect("it is read");
    let asks = is_asked.recv_timeout(Duration::from_secs(20));
    asks.expect("it asks");
    let _ = ask.kill();
    let _ = ask.wait();
}

/// Nothing can be written, as when the disk of the runtime directory is full. That is no reason
/// to keep the user from leaving.
// Mutation check: give up when no word can be left.
#[test]
fn a_logout_goes_ahead_without_a_word_of_it() {
    struct Leaves(AtomicU32);
    #[zbus::interface(name = "org.icedtea.Compositor")]
    impl Leaves {
        fn quit(&self, _until: Expiry) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let Some(desktop) = Desktop::new() else {
        return;
    };
    let name = COMPOSITOR_BUS_NAME;
    desktop.served.release_name(name).expect("it goes");
    let compositor = icedtea_bus::connect(
        zbus::connection::Builder::address(desktop.bus.address.as_str())
            .serve_at(COMPOSITOR_PATH, Leaves(AtomicU32::new(0)))
            .name(name),
    )
    .expect("a compositor");
    let word = desktop.runtime_dir.path().join("icedtea-session-Quit.lock");
    std::os::unix::fs::symlink("/dev/full", word).expect("a full disk");
    let output = desktop.ask("logout").output().expect("run it");
    assert!(output.status.success(), "{output:?}");
    let asked = compositor.interface::<_, Leaves>(COMPOSITOR_PATH);
    let asked = asked.expect("it is there");
    let asked = icedtea_bus::block_on(asked.get()).0.load(Ordering::SeqCst);
    assert_eq!((asked, desktop.shown().len()), (1, 0));
}

/// It ends with the request.
struct Ends(Mutex<std::sync::mpsc::Sender<()>>);

#[zbus::interface(name = "org.icedtea.Session")]
impl Ends {
    async fn suspend(&self, _until: Expiry) {
        let _ = self.0.lock().expect("not poisoned").send(());
        std::future::pending::<()>().await;
    }
}

struct EndsToo(Ends);

#[zbus::interface(name = "org.icedtea.Compositor")]
impl EndsToo {
    async fn quit(&self, until: Expiry) {
        self.0.suspend(until).await;
    }
}

fn compositor(desktop: &Desktop, compositor: EndsToo) -> icedtea_bus::Connection {
    icedtea_bus::connect(
        zbus::connection::Builder::address(desktop.bus.address.as_str())
            .serve_at(COMPOSITOR_PATH, compositor)
            .name(COMPOSITOR_BUS_NAME),
    )
    .expect("a compositor")
}

fn systemd(desktop: &Desktop, units: &Units) -> icedtea_bus::Connection {
    let unit = |name: &str| format!("/org/freedesktop/systemd1/unit/icedtea_2d{name}");
    let (target, service) = (unit("session_2etarget"), unit("compositor_2eservice"));
    icedtea_bus::connect(
        zbus::connection::Builder::address(desktop.bus.address.as_str())
            .serve_at(target, Target(Arc::clone(units)))
            .serve_at(service, Service(Arc::clone(units)))
            .name("org.freedesktop.systemd1"),
    )
    .expect("a systemd")
}

/// What systemd has as the state of the target, and as the result of the compositor.
type Units = Arc<Mutex<(&'static str, &'static str)>>;
struct Target(Units);
struct Service(Units);

#[zbus::interface(name = "org.freedesktop.systemd1.Unit")]
impl Target {
    #[zbus(property)]
    fn active_state(&self) -> String {
        self.0.lock().expect("not poisoned").0.to_string()
    }
}

#[zbus::interface(name = "org.freedesktop.systemd1.Service")]
impl Service {
    #[zbus(property)]
    fn result(&self) -> String {
        self.0.lock().expect("not poisoned").1.to_string()
    }
}

/// Nobody is there, or it is refused, or it does not work. A key has no menu that says so.
// Mutation checks: say nothing of any of them; leave out why.
#[test]
fn the_user_is_told_why_nothing_happens() {
    struct Fails(Option<&'static str>);
    #[zbus::interface(name = "org.icedtea.Session")]
    impl Fails {
        fn power_off(&self, _until: Expiry) -> zbus::fdo::Result<()> {
            Err(match self.0 {
                Some(why) => zbus::fdo::Error::Failed(why.to_string()),
                None => zbus::fdo::Error::AccessDenied("who are you".to_string()),
            })
        }
    }
    let Some(desktop) = Desktop::new() else {
        return;
    };
    let says = |why: &str| {
        let output = desktop.ask("poweroff").output().expect("run it");
        assert_eq!(output.status.code(), Some(1), "{why}");
        // The menu goes by this.
        let said = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(said, format!("{SESSION_CLI_ANSWER}1 {why}\n"));
        assert_eq!(desktop.told(1), ["Could not shut down"], "{why}");
        assert_eq!(*desktop.text.lock().expect("not poisoned"), why);
    };
    says("Nobody is there to do it.");
    for fails in [Some("logind does not"), None] {
        let daemon = desktop.serve(Fails(fails));
        says(fails.unwrap_or("Not allowed."));
        daemon.close().expect("it ends");
    }
}

/// The menu has its answer before the user is told, and a notification daemon that says nothing is
/// not waited for. The log has it then.
// Mutation checks: wait for the notification daemon, or not at all; answer after that, also
// if it is locked.
#[test]
fn a_notification_daemon_that_hangs_does_not_keep_the_answer() {
    let Some(desktop) = Desktop::with_slow_notifications(Duration::from_secs(4)) else {
        return;
    };
    // The notice of a lock is worth more of a wait.
    let cases = [
        ("poweroff", false, 2, "user"),
        ("poweroff", false, 2, "user"),
        ("lock", false, 30, ""),
        // It takes the notice away.
        ("lock", true, 30, ""),
    ];
    for (what, is_locked, limit, logs) in cases {
        desktop.is_locked.store(is_locked, Ordering::SeqCst);
        let code = i32::from(!is_locked);
        let start = Instant::now();
        let mut ask = desktop.ask(what);
        let mut ask = ask
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("run it");
        let mut answer = String::new();
        let said = ask.stderr.take().expect("a pipe");
        std::io::BufReader::new(said)
            .read_line(&mut answer)
            .expect("read");
        let begins = format!("{SESSION_CLI_ANSWER}{code} ");
        assert!(answer.starts_with(&begins), "{answer}");
        assert!(start.elapsed() < Duration::from_secs(2), "{what}: later");
        assert!(ask.try_wait().expect("look").is_none(), "it asks nobody");
        let output = ask.wait_with_output().expect("it ends");
        assert_eq!(output.status.code(), Some(code));
        let limit = Duration::from_secs(limit);
        assert!(start.elapsed() < limit, "{what} was held up");
        let log = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(log.contains(logs), "{log}");
    }
    let undone = "Could not shut down";
    assert_eq!(desktop.told(4), [undone, undone, NOT_LOCKED, GONE]);
}

/// The daemon goes on at the moment when the user is told that the request was given up.
// Mutation check: tell the user before it is over.
#[test]
fn what_the_user_is_told_was_given_up_is_not_done_any_more() {
    let Some(desktop) = Desktop::with_slow_notifications(Duration::from_secs(2)) else {
        return;
    };
    let (logind, hangs, _daemon) = desktop.real_daemon_that_hangs();
    let mut ask = desktop.ask("poweroff").spawn().expect("run it");
    let start = Instant::now();
    while desktop.shown().is_empty() {
        assert!(start.elapsed() < Duration::from_secs(60), "nothing is said");
        std::thread::sleep(Duration::from_millis(5));
    }
    hangs.store(false, Ordering::SeqCst);
    assert!(!ask.wait().expect("it ends").success());
    assert!(desktop.ask("suspend").status().expect("run it").success());
    assert_eq!(logind.calls(), [LogindCall::Power(PowerAction::Suspend)]);
}

/// Whoever asks is told of the lock in one notification, whichever process it is. The daemon
/// refuses: nothing may lock any more. A lock takes it away.
// Mutation checks: forget the last one; tell nobody of a refusal or a failure; replace a notification that
// another daemon gave the same number.
#[test]
fn there_is_one_notice_for_all_requests() {
    let Some(desktop) = Desktop::new() else {
        return;
    };
    let lock = || desktop.ask("lock").status().expect("run it").code();
    assert_eq!(lock(), Some(1));
    assert_eq!(desktop.shown(), [NOT_LOCKED]);
    for fails in [false, true] {
        let daemon = desktop.serve(Refuses(fails));
        assert_eq!(lock(), Some(1));
        assert_eq!(desktop.shown(), [format!("instead: {NOT_LOCKED}")]);
        daemon.close().expect("it ends");
    }

    let name = "org.freedesktop.Notifications";
    desktop.served.release_name(name).expect("it ends");
    let shown = Notifications(Arc::clone(&desktop.shown), Arc::default(), Duration::ZERO);
    let other = icedtea_bus::connect(
        zbus::connection::Builder::address(desktop.bus.address.as_str())
            .serve_at("/org/freedesktop/Notifications", shown)
            .name(name),
    );
    let _other = other.expect("another one");
    assert_eq!(lock(), Some(1));
    assert_eq!(desktop.shown(), [NOT_LOCKED]);

    desktop.is_locked.store(true, Ordering::SeqCst);
    assert_eq!(lock(), Some(0));
    assert_eq!(desktop.shown(), [GONE]);
    assert_eq!(lock(), Some(0));
    assert_eq!(desktop.shown(), Vec::<String>::new());
}

/// Nobody has the request then, and the user is told that it is not locked, unless it is.
// Mutation checks: tell nobody; do not ask the compositor.
#[test]
fn a_lock_without_a_daemon_tells_the_user() {
    let Some(desktop) = Desktop::new() else {
        return;
    };
    for locked in [false, true] {
        desktop.is_locked.store(locked, Ordering::SeqCst);
        let status = desktop.ask("lock").status().expect("run it");
        assert_eq!(status.code(), Some(i32::from(!locked)), "{status}");
        let says = if locked { GONE } else { NOT_LOCKED };
        assert_eq!(desktop.shown(), [says]);
    }
}

/// What is known of the last notice cannot be read, so it cannot be taken away either. The user
/// is told all the same, once the daemon is late and once it has ended.
// Mutation check: end with the error.
#[test]
fn the_user_is_told_without_a_record_of_it() {
    let Some(desktop) = Desktop::new() else {
        return;
    };
    let record = desktop.runtime_dir.path().join("icedtea-session-notice");
    std::fs::create_dir(record).expect("in its place");
    let daemon = desktop.daemon(&Arc::default());
    let lock = desktop.ask("lock").spawn().expect("run it");
    wait_for("the user is not told", || desktop.shown() == [NOT_LOCKED]);
    daemon.close().expect("it ends");
    let output = lock.wait_with_output().expect("it ends");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(desktop.shown(), [NOT_LOCKED]);
}

/// The notification daemon takes its time as the first request tells the user. The lock comes
/// and goes meanwhile, and the next request is a new one.
// Mutation checks: tell the user in the thread that waits; keep the next one from asking until
// the user was told.
#[test]
fn a_notification_daemon_that_hangs_keeps_nobody_from_locking() {
    let Some(desktop) = Desktop::with_slow_notifications(Duration::from_secs(4)) else {
        return;
    };
    let (logind, hangs, _daemon) = desktop.real_daemon_that_hangs();
    let mut first = desktop.ask("lock").spawn().expect("run it");
    wait_for("the user is not told", || desktop.shown() == [NOT_LOCKED]);
    let told = Instant::now();
    hangs.store(false, Ordering::SeqCst);
    wait_for("no lock", || desktop.is_locked.load(Ordering::SeqCst));
    std::thread::sleep(Duration::from_millis(500));
    desktop.is_locked.store(false, Ordering::SeqCst);
    let mut second = desktop.ask("lock").spawn().expect("run it");
    wait_for("no second lock", || count(&logind, &LogindCall::Lock) == 2);
    assert!(told.elapsed() < Duration::from_secs(3), "it was held up");
    for asks in [&mut first, &mut second] {
        assert!(asks.wait().expect("it ends").success());
    }
    assert_eq!(desktop.shown(), [GONE]);
}
