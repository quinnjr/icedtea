//! The `logind` bus adapter (`ZbusLogind`, the `Manager`/`Session` proxies,
//! `Inhibit` args, and the `PrepareForSleep`/`Lock`/`Unlock` signal dispatch)
//! exercised against a minimal in-process fake `org.freedesktop.login1`.
//!
//! Production logind is on the **system** bus, which a test must not touch:
//! `suspend`/`power-off` on a developer's or CI machine would take the box
//! down. So each test stands up a private `dbus-daemon`, claims
//! `org.freedesktop.login1` on it with a `#[zbus::interface]` mock, and points
//! `ZbusLogind` at that bus through its existing `with_connection` seam (and
//! [`run_signal_loop_on`] for the signal path). The production
//! `ZbusLogind::connect` / `spawn_signal_loop` still use the real system bus.
//!
//! Tests skip visibly (a greppable `LEXSKIP:` marker), the same posture
//! `settings/tests/interaction.rs` takes, when no `dbus-daemon` binary exists
//! — **CI must provide `dbus-daemon` for these to run**.

use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_contract::Expiry;
use icedtea_session::flow::LockFlow;
use icedtea_session::logind::{
    INHIBIT_DELAY_MAX, INHIBIT_MARGIN, INHIBIT_WHO, InhibitMode, LOGIND_CALL_TIMEOUT, Logind,
    LogindEvents, PowerAction, SharedLogindEvents, SleepInhibitor, ZbusLogind, run_signal_loop_on,
};
use icedtea_session::wm_client::RecordingWm;
use zbus::zvariant::{OwnedFd as ZOwnedFd, OwnedObjectPath};

mod support;

use support::{PrivateBus, SKIP_MARKER, spawn};

const LOGIN1_NAME: &str = "org.freedesktop.login1";
const MANAGER_PATH: &str = "/org/freedesktop/login1";
const SESSION_PATH: &str = "/org/freedesktop/login1/session/c1";
const MANAGER_IFACE: &str = "org.freedesktop.login1.Manager";
const SESSION_IFACE: &str = "org.freedesktop.login1.Session";
const NO_BUS: &str = "no dbus-daemon (could not start a private session bus)";

/// Everything the mock observed.
#[derive(Default)]
struct Recorded {
    calls: Mutex<Vec<String>>,
    inhibit: Mutex<Vec<(String, String, String)>>,
    interactive: Mutex<Vec<bool>>,
    locks: AtomicUsize,
    unlocks: AtomicUsize,
    /// `None` is a logind that does not say.
    inhibit_delay_max_usec: Mutex<Option<u64>>,
    /// It does not answer when it is asked for that.
    stalls: AtomicBool,
    is_sleep_near: AtomicBool,
}

/// `org.freedesktop.login1.Manager` at [`MANAGER_PATH`].
struct ManagerIface {
    recorded: Arc<Recorded>,
}

#[zbus::interface(name = "org.freedesktop.login1.Manager")]
impl ManagerIface {
    fn get_session(&self, session_id: &str) -> OwnedObjectPath {
        self.recorded
            .calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(format!("GetSession({session_id})"));
        OwnedObjectPath::try_from(SESSION_PATH).expect("a valid object path")
    }

    // logind's member is `GetSessionByPID`, not the PascalCase
    // `GetSessionByPid` the macro would generate.
    #[zbus(name = "GetSessionByPID")]
    fn get_session_by_pid(&self, pid: u32) -> OwnedObjectPath {
        self.recorded
            .calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(format!("GetSessionByPID({pid})"));
        OwnedObjectPath::try_from(SESSION_PATH).expect("a valid object path")
    }

    fn inhibit(&self, what: &str, who: &str, _why: &str, mode: &str) -> ZOwnedFd {
        self.recorded
            .inhibit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((what.to_string(), who.to_string(), mode.to_string()));
        let (read, write) = std::io::pipe().expect("a pipe");
        drop(write);
        let read: OwnedFd = read.into();
        read.into()
    }

    #[zbus(property, name = "InhibitDelayMaxUSec")]
    async fn inhibit_delay_max_usec(&self) -> zbus::fdo::Result<u64> {
        if self.recorded.stalls.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        let max = *self.recorded.inhibit_delay_max_usec.lock().unwrap();
        max.ok_or_else(|| zbus::fdo::Error::UnknownProperty("no such".to_string()))
    }

    #[zbus(property)]
    fn preparing_for_sleep(&self) -> bool {
        self.recorded.is_sleep_near.load(Ordering::SeqCst)
    }

    fn suspend(&self, interactive: bool) {
        self.record("suspend", interactive);
    }

    fn hibernate(&self, interactive: bool) {
        self.record("hibernate", interactive);
    }

    fn power_off(&self, interactive: bool) {
        self.record("power_off", interactive);
    }

    /// The real one asks the bus who calls, too, and refuses one that has left.
    async fn reboot(
        &self,
        interactive: bool,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] bus: &zbus::Connection,
    ) -> zbus::fdo::Result<()> {
        while self.recorded.stalls.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let sender = header.sender().expect("a sender").to_owned();
        let dbus = zbus::fdo::DBusProxy::new(bus).await?;
        if !dbus.name_has_owner(sender.into()).await? {
            self.record("refused", interactive);
            return Err(zbus::fdo::Error::AccessDenied("who are you".to_string()));
        }
        self.record("reboot", interactive);
        Ok(())
    }
}

impl ManagerIface {
    fn record(&self, action: &str, interactive: bool) {
        self.recorded
            .calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(format!("{action}({interactive})"));
        self.recorded
            .interactive
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(interactive);
    }
}

/// `org.freedesktop.login1.Session` at [`SESSION_PATH`].
struct SessionIface {
    recorded: Arc<Recorded>,
}

#[zbus::interface(name = "org.freedesktop.login1.Session")]
impl SessionIface {
    fn lock(&self) {
        self.recorded.locks.fetch_add(1, Ordering::SeqCst);
    }

    fn unlock(&self) {
        self.recorded.unlocks.fetch_add(1, Ordering::SeqCst);
    }
}

/// The fake login1 service on its own private bus.
struct FakeLogind {
    bus: PrivateBus,
    recorded: Arc<Recorded>,
    service: zbus::blocking::Connection,
}

impl FakeLogind {
    /// `Err(NO_BUS)` when no `dbus-daemon` can be started (the visible-skip
    /// case); any other `Err` is a real setup failure the test must surface.
    fn spawn() -> Result<FakeLogind, String> {
        let bus = spawn().ok_or_else(|| NO_BUS.to_string())?;
        let recorded = Arc::new(Recorded::default());
        let service = zbus::blocking::connection::Builder::address(bus.address.as_str())
            .map_err(|e| format!("address: {e}"))?
            .name(LOGIN1_NAME)
            .map_err(|e| format!("claim {LOGIN1_NAME}: {e}"))?
            .serve_at(
                MANAGER_PATH,
                ManagerIface {
                    recorded: Arc::clone(&recorded),
                },
            )
            .map_err(|e| format!("serve Manager: {e}"))?
            .serve_at(
                SESSION_PATH,
                SessionIface {
                    recorded: Arc::clone(&recorded),
                },
            )
            .map_err(|e| format!("serve Session: {e}"))?
            .build()
            .map_err(|e| format!("build service: {e}"))?;
        Ok(FakeLogind {
            bus,
            recorded,
            service,
        })
    }

    /// A `ZbusLogind` whose discovery and calls go to this fake.
    fn logind(&self, xdg_session_id: Option<&str>, pid: u32) -> ZbusLogind {
        let address = self.bus.address.clone();
        let connect = move |limit| {
            zbus::blocking::connection::Builder::address(address.as_str())?
                .method_timeout(limit)
                .build()
        };
        ZbusLogind::with_connections(connect, xdg_session_id, pid)
            .expect("resolve the fake session")
    }

    fn clear_calls(&self) {
        self.recorded
            .calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    fn calls(&self) -> Vec<String> {
        self.recorded
            .calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn emit_prepare_for_sleep(&self, going_to_sleep: bool) {
        self.service
            .emit_signal(
                None::<&str>,
                MANAGER_PATH,
                MANAGER_IFACE,
                "PrepareForSleep",
                &going_to_sleep,
            )
            .expect("emit PrepareForSleep");
    }

    fn emit_session_lock(&self) {
        self.service
            .emit_signal(None::<&str>, SESSION_PATH, SESSION_IFACE, "Lock", &())
            .expect("emit Lock");
    }

    fn emit_session_unlock(&self) {
        self.service
            .emit_signal(None::<&str>, SESSION_PATH, SESSION_IFACE, "Unlock", &())
            .expect("emit Unlock");
    }
}

/// The signal loop's sink: records what the daemon would act on.
#[derive(Default)]
struct RecordingEvents {
    sleeps: Mutex<Vec<bool>>,
    locks: AtomicUsize,
    unlocks: AtomicUsize,
}

impl LogindEvents for RecordingEvents {
    fn sleep_is_near(&self, _is_near: bool) {}

    fn prepare_for_sleep(&self, going_to_sleep: bool) {
        self.sleeps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(going_to_sleep);
    }

    fn lock(&self) {
        self.locks.fetch_add(1, Ordering::SeqCst);
    }

    fn unlock(&self) {
        self.unlocks.fetch_add(1, Ordering::SeqCst);
    }

    fn login_is_gone(&self) {
        panic!("no login session is ended here");
    }
}

fn fake_logind(test: &str) -> Option<FakeLogind> {
    match FakeLogind::spawn() {
        Ok(fake) => Some(fake),
        Err(err) if err == NO_BUS => {
            eprintln!("{SKIP_MARKER} {test} skipped — {NO_BUS}");
            None
        }
        Err(err) => panic!("fake logind setup failed: {err}"),
    }
}

/// Success criterion 1: both discovery paths. With `$XDG_SESSION_ID` set the
/// hint is cross-checked against `GetSessionByPID`; with no id the pid lookup
/// is used directly.
#[test]
fn discovery_uses_the_xdg_session_id_and_the_pid_fallback() {
    let Some(fake) = fake_logind("discovery_uses_the_xdg_session_id_and_the_pid_fallback") else {
        return;
    };

    let hinted = fake.logind(Some("c1"), 4242);
    assert_eq!(hinted.session_path().as_str(), SESSION_PATH);
    let calls = fake.calls();
    assert!(calls.contains(&"GetSession(c1)".to_string()), "{calls:?}");
    assert!(
        calls.contains(&"GetSessionByPID(4242)".to_string()),
        "the hint must be cross-checked: {calls:?}"
    );

    fake.clear_calls();
    let by_pid = fake.logind(None, 4242);
    assert_eq!(by_pid.session_path().as_str(), SESSION_PATH);
    let calls = fake.calls();
    assert_eq!(calls, vec!["GetSessionByPID(4242)".to_string()]);
}

/// `Inhibit` reaches logind with the reviewed `who`, `what`, and `delay` mode.
#[test]
fn inhibit_sends_the_reviewed_who_what_and_mode() {
    let Some(fake) = fake_logind("inhibit_sends_the_reviewed_who_what_and_mode") else {
        return;
    };
    let logind = fake.logind(None, 4242);
    let _fd = logind
        .inhibit("sleep", "lock screen before suspend", InhibitMode::Delay)
        .expect("inhibit returns an fd");

    let seen = fake
        .recorded
        .inhibit
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    assert_eq!(
        seen,
        vec![(
            "sleep".to_string(),
            INHIBIT_WHO.to_string(),
            "delay".to_string()
        )]
    );
    assert_eq!(INHIBIT_WHO, "icedtea-session");
}

/// It can change, and an old logind may not have it.
// Mutation check: misspell the property, take it for ms, or forget what it said.
#[test]
fn how_long_sleep_can_be_held_up_is_asked_each_time() {
    let Some(fake) = fake_logind("how_long_sleep_can_be_held_up_is_asked_each_time") else {
        return;
    };
    let logind = fake.logind(None, 4242);
    for (says, max) in [
        (None, INHIBIT_DELAY_MAX),
        (Some(1_500_000), Duration::from_millis(1500)),
        (Some(60_000_000), Duration::from_secs(60)),
        (Some(u64::MAX), Duration::from_micros(u64::MAX)),
    ] {
        *fake.recorded.inhibit_delay_max_usec.lock().unwrap() = says;
        assert_eq!(logind.inhibit_delay_max(), max);
    }
    *fake.recorded.inhibit_delay_max_usec.lock().unwrap() = Some(1_000_000);
    assert_eq!(logind.inhibit_delay_max(), Duration::from_secs(1));
    // It does not say this time.
    *fake.recorded.inhibit_delay_max_usec.lock().unwrap() = None;
    assert_eq!(logind.inhibit_delay_max(), Duration::from_secs(1));
}

/// It grants the inhibitor, and then answers nothing more.
// Mutation check: let the proxy cache.
#[test]
fn a_logind_that_stalls_does_not_block_the_daemon() {
    let Some(fake) = fake_logind("a_logind_that_stalls_does_not_block_the_daemon") else {
        return;
    };
    fake.recorded.stalls.store(true, Ordering::SeqCst);
    let logind = fake.logind(None, 4242);
    let (done, is_done) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let inhibitor = SleepInhibitor::acquire(&logind);
        let _ = done.send(inhibitor.map(|inhibitor| inhibitor.holds_for));
    });
    let holds_for = is_done
        .recv_timeout(Duration::from_secs(10))
        .expect("it is not waited for without end");
    assert_eq!(
        holds_for.expect("it is held"),
        INHIBIT_DELAY_MAX - INHIBIT_MARGIN
    );
}

/// All four power actions reach logind with `interactive == false`: a change
/// to `true` compiles but would make logind prompt polkit, so the wire is
/// pinned here.
#[test]
fn power_actions_are_non_interactive_on_the_wire() {
    let Some(fake) = fake_logind("power_actions_are_non_interactive_on_the_wire") else {
        return;
    };
    let logind = fake.logind(None, 4242);
    fake.clear_calls();
    for action in [
        PowerAction::Suspend,
        PowerAction::Hibernate,
        PowerAction::PowerOff,
        PowerAction::Reboot,
    ] {
        logind.power(action, Expiry::of_now()).expect("it answers");
    }
    let calls = ["suspend", "hibernate", "power_off", "reboot"];
    assert_eq!(fake.calls(), calls.map(|call| format!("{call}(false)")));

    let seen = fake
        .recorded
        .interactive
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    assert_eq!(
        seen,
        vec![false; 4],
        "power actions must reach logind non-interactively"
    );
}

/// polkit may take its time. That is no reason to call it a failure.
// Mutation check: give logind no longer than for any other call.
#[test]
fn a_logind_that_takes_its_time_is_waited_for() {
    let Some(fake) = fake_logind("a_logind_that_takes_its_time_is_waited_for") else {
        return;
    };
    let logind = fake.logind(None, 4242);
    fake.recorded.stalls.store(true, Ordering::SeqCst);
    let recorded = Arc::clone(&fake.recorded);
    std::thread::spawn(move || {
        std::thread::sleep(LOGIND_CALL_TIMEOUT * 2);
        recorded.stalls.store(false, Ordering::SeqCst);
    });
    logind
        .power(PowerAction::Reboot, Expiry::of_now())
        .expect("it answers in time");
}

/// The bus takes longer to let us in than the request holds. logind never hears of it.
// Mutation check: look at the time before that.
#[test]
fn nothing_is_asked_of_logind_once_the_request_is_over() {
    let Some(fake) = fake_logind("nothing_is_asked_of_logind_once_the_request_is_over") else {
        return;
    };
    let address = fake.bus.address.clone();
    let delay = Duration::from_millis(300);
    let connect = move |limit| {
        std::thread::sleep(delay);
        zbus::blocking::connection::Builder::address(address.as_str())?
            .method_timeout(limit)
            .build()
    };
    let logind = ZbusLogind::with_connections(connect, None, 4242).expect("the session");
    fake.clear_calls();
    let late = logind.power(PowerAction::Suspend, Expiry::after(delay / 2));
    assert_eq!(
        late.expect_err("too late").kind(),
        std::io::ErrorKind::TimedOut
    );
    assert_eq!(fake.calls(), Vec::<String>::new());
}

/// A logind that goes on after that was over does not do it then, though it has the call: it
/// asks who called, and they have left.
// Mutation check: ask over the connection that stays.
#[test]
fn a_logind_that_goes_on_late_refuses_the_power_action() {
    let Some(fake) = fake_logind("a_logind_that_goes_on_late_refuses_the_power_action") else {
        return;
    };
    let logind = fake.logind(None, 4242);
    fake.recorded.stalls.store(true, Ordering::SeqCst);
    fake.clear_calls();
    let until = Expiry::after(Duration::from_millis(300));
    let unknown = logind.power(PowerAction::Reboot, until);
    assert_eq!(
        unknown.expect_err("it stalls").kind(),
        std::io::ErrorKind::WouldBlock
    );
    fake.recorded.stalls.store(false, Ordering::SeqCst);
    logind.lock().expect("other calls go on");
    let start = Instant::now();
    while fake.calls().is_empty() {
        assert!(start.elapsed() < Duration::from_secs(20), "nothing came");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(fake.calls(), ["refused(false)"]);
}

/// `Session.Lock`/`Session.Unlock` reach the session object.
#[test]
fn lock_and_unlock_reach_the_session_object() {
    let Some(fake) = fake_logind("lock_and_unlock_reach_the_session_object") else {
        return;
    };
    let logind = fake.logind(None, 4242);
    logind.lock().expect("lock");
    logind.unlock().expect("unlock");

    assert_eq!(fake.recorded.locks.load(Ordering::SeqCst), 1);
    assert_eq!(fake.recorded.unlocks.load(Ordering::SeqCst), 1);
}

/// Real `PrepareForSleep`/`Lock`/`Unlock` signals emitted by (fake) logind are
/// classified and delivered to the events sink — the one path the pure
/// `classify_signal` unit test cannot cover.
#[test]
fn logind_signals_reach_the_events_sink() {
    let Some(fake) = fake_logind("logind_signals_reach_the_events_sink") else {
        return;
    };

    let sink = Arc::new(RecordingEvents::default());
    let events: SharedLogindEvents = sink.clone();
    let path = OwnedObjectPath::try_from(SESSION_PATH).expect("a valid object path");
    let conn = zbus::block_on(async {
        zbus::connection::Builder::address(fake.bus.address.as_str())?
            .build()
            .await
    })
    .expect("client connection to the private bus");
    let _loop_thread = std::thread::spawn(move || {
        zbus::block_on(async move {
            let _ = run_signal_loop_on(conn, &path, events).await;
        });
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        fake.emit_prepare_for_sleep(true);
        fake.emit_session_lock();
        fake.emit_session_unlock();
        if sink
            .sleeps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&true)
            && sink.locks.load(Ordering::SeqCst) > 0
            && sink.unlocks.load(Ordering::SeqCst) > 0
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "logind signals never reached the events sink"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Another user of the system bus can unlock nothing, and end no sleep, with a signal that
/// looks like logind's. A logind that was restarted is still heard.
// Mutation check: do not look at who sent it, or do not follow who logind is.
#[test]
fn only_logind_is_taken_for_logind() {
    let Some(fake) = fake_logind("only_logind_is_taken_for_logind") else {
        return;
    };
    let connect = || {
        zbus::blocking::connection::Builder::address(fake.bus.address.as_str())
            .and_then(|bus| bus.build())
            .expect("a connection to the private bus")
    };
    let sink = Arc::new(RecordingEvents::default());
    let events: SharedLogindEvents = sink.clone();
    let path = OwnedObjectPath::try_from(SESSION_PATH).expect("a valid object path");
    let conn = connect();
    let to = conn.unique_name().expect("a name").to_string();
    let _loop_thread = std::thread::spawn(move || {
        zbus::block_on(run_signal_loop_on(conn.into_inner(), &path, events))
    });
    let is_heard = |count: usize| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while sink.locks.load(Ordering::SeqCst) < count {
            assert!(Instant::now() < deadline, "logind is not heard");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    // Sent to it alone, so that it does not have to be subscribed yet.
    let send = |from: &zbus::blocking::Connection, what: &str| {
        from.emit_signal(Some(to.as_str()), SESSION_PATH, SESSION_IFACE, what, &())
            .expect("send");
    };
    // Until it listens.
    let deadline = Instant::now() + Duration::from_secs(5);
    while sink.locks.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < deadline, "logind is not heard");
        send(&fake.service, "Lock");
        std::thread::sleep(Duration::from_millis(50));
    }
    // This comes after the last of those, and not before it is known who logind is.
    fake.emit_prepare_for_sleep(false);
    while sink.sleeps.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "logind is not heard");
        std::thread::sleep(Duration::from_millis(20));
    }
    let other = connect();
    // More than there is room for.
    let before = sink.locks.load(Ordering::SeqCst);
    for _ in 0..500 {
        send(&other, "Unlock");
    }
    send(&fake.service, "Lock");
    is_heard(before + 1);
    // It is the new logind from here on.
    let name = "org.freedesktop.login1";
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(sink.unlocks.load(Ordering::SeqCst), 0, "anyone can unlock");
    fake.service.release_name(name).expect("release");
    other.request_name(name).expect("the name");
    let before = sink.locks.load(Ordering::SeqCst);
    send(&other, "Lock");
    is_heard(before + 1);
}

/// Sleep is announced, and is over, while nobody listens. The daemon asks for the lock all the
/// same, and has an inhibitor for the next sleep.
// Mutation checks: do not ask logind; misspell the property.
#[test]
fn sleep_that_was_missed_is_asked_for() {
    let Some(fake) = fake_logind("sleep_that_was_missed_is_asked_for") else {
        return;
    };
    let flow = Arc::new(LockFlow::with_timing(
        Arc::new(fake.logind(None, 4242)),
        Arc::new(RecordingWm::new(false)),
        Some("true".to_string()),
        true,
        Duration::from_millis(5),
        Duration::from_millis(50),
    ));
    let path = OwnedObjectPath::try_from(SESSION_PATH).expect("a valid object path");
    let listen_until = |is_done: &dyn Fn() -> bool| {
        let conn = zbus::blocking::connection::Builder::address(fake.bus.address.as_str())
            .and_then(|bus| bus.build())
            .expect("a connection to the private bus");
        let (events, path): (SharedLogindEvents, _) = (flow.clone(), path.clone());
        let ours = conn.clone().into_inner();
        let listens =
            std::thread::spawn(move || zbus::block_on(run_signal_loop_on(ours, &path, events)));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !is_done() {
            assert!(Instant::now() < deadline, "it was missed");
            std::thread::sleep(Duration::from_millis(10));
        }
        conn.close().expect("hang up");
        listens
            .join()
            .expect("no panic")
            .expect("it was subscribed");
    };
    let locks = || fake.recorded.locks.load(Ordering::SeqCst);
    let inhibitors = || {
        let inhibit = fake.recorded.inhibit.lock().unwrap();
        inhibit
            .iter()
            .filter(|(_, _, mode)| mode == "delay")
            .count()
    };
    assert_eq!((locks(), inhibitors()), (0, 1));
    fake.recorded.is_sleep_near.store(true, Ordering::SeqCst);
    fake.emit_prepare_for_sleep(true);
    listen_until(&|| locks() == 1);
    assert_eq!(inhibitors(), 1);
    // Until it has let go: one that it still has it keeps.
    let deadline = Instant::now() + Duration::from_secs(10);
    while flow.holds_sleep() {
        assert!(Instant::now() < deadline, "it does not let go");
        std::thread::sleep(Duration::from_millis(5));
    }
    fake.recorded.is_sleep_near.store(false, Ordering::SeqCst);
    fake.emit_prepare_for_sleep(false);
    listen_until(&|| inhibitors() == 2);
    assert_eq!(locks(), 1);
}
