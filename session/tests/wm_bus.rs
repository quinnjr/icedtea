//! The `org.icedtea.Compositor` client's lock-change subscription
//! (`ZbusWmClient::subscribe_lock_changed` → `run_lock_changed_loop_on`),
//! exercised against a minimal in-process fake compositor on a private
//! `dbus-daemon`.
//!
//! The production subscription rides the **session** bus, which a test must
//! not touch (a real compositor or a sibling test's bus is on it). Each test
//! here stands up its own `dbus-daemon`, serves a `#[zbus::interface]` stub at
//! `COMPOSITOR_PATH` that claims `org.icedtea.Compositor`, and points a
//! `ZbusWmClient` at it through `ZbusWmClient::with_connections`.
//!
//! Tests skip visibly (a greppable `LEXSKIP:` marker, the same posture
//! `fake_logind.rs` takes) when no `dbus-daemon` binary exists — **CI must
//! provide `dbus-daemon` for these to run**.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_contract::{
    COMPOSITOR_BUS_NAME, COMPOSITOR_CONTRACT_VERSION, COMPOSITOR_IFACE, COMPOSITOR_PATH,
    LockScreenState,
};
use icedtea_session::wm_client::{
    COMPOSITOR_CALL_TIMEOUT, LockScreen, LockState, WmClient, ZbusWmClient, version_mismatch,
};

/// How long a freshly spawned `dbus-daemon` gets to print its address.
const BUS_BOOT: Duration = Duration::from_secs(5);
/// The version of a compositor that does not answer when it is asked for it.
const STALLS: u32 = u32::MAX;
const NO_BUS: &str = "no dbus-daemon (could not start a private session bus)";

/// A private session-bus instance this test owns outright, killed on drop.
struct PrivateBus {
    address: String,
    child: Child,
}

impl PrivateBus {
    fn spawn() -> Option<PrivateBus> {
        let mut child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let stdout = child.stdout.take()?;
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let started = Instant::now();
        if reader.read_line(&mut line).ok()? == 0 || started.elapsed() > BUS_BOOT {
            let _ = child.kill();
            return None;
        }
        let address = line.trim().to_string();
        if address.is_empty() {
            let _ = child.kill();
            return None;
        }
        Some(PrivateBus { address, child })
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A stub `org.icedtea.Compositor`: a `Version` property and an `IsLocked`
/// method, enough for the version check and the "skew must not fake an
/// unlock" assertion. The `SessionLockChanged` signals are emitted directly on
/// the service connection.
struct CompositorStub {
    version: u32,
    locked: bool,
}

#[zbus::interface(name = "org.icedtea.Compositor")]
impl CompositorStub {
    fn is_locked(&self) -> bool {
        self.locked
    }

    #[zbus(out_args("locked", "state"))]
    fn lock_screen(&self) -> (bool, u8) {
        (self.locked, LockScreenState::Shown as u8)
    }

    #[zbus(property)]
    async fn version(&self) -> u32 {
        if self.version == STALLS {
            std::future::pending::<()>().await;
        }
        self.version
    }
}

/// A compositor that answers whoever wants to end the session only after a while, and has noted
/// by then whether they were still there.
struct Hangs(std::sync::mpsc::Sender<bool>);

#[zbus::interface(name = "org.icedtea.Compositor")]
impl Hangs {
    async fn quit(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] bus: &zbus::Connection,
    ) {
        std::thread::sleep(COMPOSITOR_CALL_TIMEOUT * 2);
        let dbus = zbus::fdo::DBusProxy::new(bus).await.expect("the bus");
        let sender = header.sender().expect("a sender").to_owned();
        let is_there = dbus.name_has_owner(sender.into()).await.expect("an answer");
        let _ = self.0.send(is_there);
    }
}

/// The fake compositor on its own private bus.
struct FakeCompositor {
    bus: PrivateBus,
    service: zbus::blocking::Connection,
}

impl FakeCompositor {
    /// `Err(NO_BUS)` when no `dbus-daemon` can be started (the visible-skip
    /// case); any other `Err` is a real setup failure the test must surface.
    fn spawn(version: u32, locked: bool) -> Result<FakeCompositor, String> {
        let bus = PrivateBus::spawn().ok_or_else(|| NO_BUS.to_string())?;
        let service = zbus::blocking::connection::Builder::address(bus.address.as_str())
            .map_err(|e| format!("address: {e}"))?
            .name(COMPOSITOR_BUS_NAME)
            .map_err(|e| format!("claim {COMPOSITOR_BUS_NAME}: {e}"))?
            .serve_at(COMPOSITOR_PATH, CompositorStub { version, locked })
            .map_err(|e| format!("serve Compositor: {e}"))?
            .build()
            .map_err(|e| format!("build service: {e}"))?;
        Ok(FakeCompositor { bus, service })
    }

    /// A `ZbusWmClient` pointed at this private bus. `with_connections` reads
    /// the stub's `Version`, so the stub must be served before this is called.
    fn client(&self) -> ZbusWmClient {
        client_at(&self.bus.address).expect("build the client")
    }

    fn emit_lock_changed(&self, seq: u64, locked: bool) {
        self.service
            .emit_signal(
                None::<&str>,
                COMPOSITOR_PATH,
                COMPOSITOR_IFACE,
                "SessionLockChanged",
                &(seq, locked),
            )
            .expect("emit SessionLockChanged");
    }

    /// A body that is not `(seq, locked)`: the subscription must drop it
    /// without panicking.
    fn emit_wrong_arity(&self, seq: u64) {
        self.service
            .emit_signal(
                None::<&str>,
                COMPOSITOR_PATH,
                COMPOSITOR_IFACE,
                "SessionLockChanged",
                &(seq,),
            )
            .expect("emit malformed SessionLockChanged");
    }
}

fn client_at(address: &str) -> zbus::Result<ZbusWmClient> {
    let address = address.to_string();
    ZbusWmClient::with_connections(move || {
        zbus::blocking::connection::Builder::address(address.as_str())?
            .method_timeout(COMPOSITOR_CALL_TIMEOUT)
            .build()
    })
}

fn fake_compositor(test: &str, version: u32, locked: bool) -> Option<FakeCompositor> {
    match FakeCompositor::spawn(version, locked) {
        Ok(fake) => Some(fake),
        Err(err) if err == NO_BUS => {
            eprintln!("LEXSKIP: {test} skipped — {NO_BUS}");
            None
        }
        Err(err) => panic!("fake compositor setup failed: {err}"),
    }
}

/// Keep emitting `emit()` until `pred` accepts the callback log or the
/// deadline passes. The subscription's async `AddMatch` races the first
/// emission, so a single blind emit would be flaky.
fn wait_until(
    seen: &Arc<Mutex<Vec<bool>>>,
    pred: impl Fn(&[bool]) -> bool,
    mut emit: impl FnMut(),
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if pred(&snapshot) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out; saw {snapshot:?}");
        emit();
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The daemon starts all the same.
// Mutation check: read the version through a proxy that caches.
#[test]
fn a_compositor_that_stalls_does_not_block_the_daemon() {
    let test = "a_compositor_that_stalls_does_not_block_the_daemon";
    let Some(fake) = fake_compositor(test, STALLS, true) else {
        return;
    };
    let address = fake.bus.address.clone();
    let (done, is_done) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let wm = client_at(&address).expect("build the client");
        let _ = done.send((wm.is_locked(), wm.contract_mismatch()));
    });
    let (is_locked, complaint) = is_done
        .recv_timeout(Duration::from_secs(10))
        .expect("it is not waited for without end");
    assert!(is_locked);
    let complaint = complaint.expect("a complaint");
    assert!(!complaint.contains("restart"), "not outdated: {complaint}");
}

/// A retained subscriber records the compositor's changes in order, and a
/// wrong-arity body is ignored rather than panicking the loop thread.
#[test]
fn lock_changed_signals_reach_the_callback_in_order_and_bad_bodies_are_ignored() {
    let Some(fake) = fake_compositor(
        "lock_changed_signals_reach_the_callback_in_order_and_bad_bodies_are_ignored",
        COMPOSITOR_CONTRACT_VERSION,
        false,
    ) else {
        return;
    };
    let wm = fake.client();

    let seen = Arc::new(Mutex::new(Vec::<bool>::new()));
    let sink = Arc::clone(&seen);
    let _handle = wm
        .subscribe_lock_changed(
            Box::new(|_| {}),
            Box::new(move |locked| {
                sink.lock().unwrap_or_else(|e| e.into_inner()).push(locked);
            }),
        )
        .expect("the client supports subscriptions");

    wait_until(
        &seen,
        |v| v.contains(&true),
        || fake.emit_lock_changed(1, true),
    );
    wait_until(
        &seen,
        |v| v.last() == Some(&false),
        || fake.emit_lock_changed(2, false),
    );

    // A malformed body from the real sender is delivered to the loop but must
    // be dropped without a panic.
    fake.emit_wrong_arity(3);
    std::thread::sleep(Duration::from_millis(200));

    let log = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let deduped = log
        .iter()
        .copied()
        .fold(Vec::<bool>::new(), |mut acc, locked| {
            if acc.last() != Some(&locked) {
                acc.push(locked);
            }
            acc
        });
    assert_eq!(deduped, vec![true, false], "callback saw {log:?}");
}

/// The compositor is still asked, and answers, while many changes wait to be heard.
// Mutation check: have the subscription use the connection of the calls.
#[test]
fn changes_that_wait_do_not_hold_up_an_answer() {
    let test = "changes_that_wait_do_not_hold_up_an_answer";
    let Some(fake) = fake_compositor(test, COMPOSITOR_CONTRACT_VERSION, true) else {
        return;
    };
    let wm = fake.client();
    let (heard, is_heard) = std::sync::mpsc::channel();
    let (go_on, may_go_on) = std::sync::mpsc::channel::<()>();
    let _handle = wm
        .subscribe_lock_changed(
            Box::new(|_| {}),
            Box::new(move |_| {
                let _ = heard.send(());
                let _ = may_go_on.recv();
            }),
        )
        .expect("the client supports subscriptions");
    let deadline = Instant::now() + Duration::from_secs(5);
    while is_heard.try_recv().is_err() {
        assert!(Instant::now() < deadline, "no change is heard");
        fake.emit_lock_changed(1, true);
        std::thread::sleep(Duration::from_millis(50));
    }
    for seq in 0..500 {
        fake.emit_lock_changed(seq, true);
    }
    for _ in 0..3 {
        assert_eq!(wm.lock_state(), LockState::Locked);
    }
    drop(go_on);
}

/// A same-user peer that does not own `org.icedtea.Compositor` cannot forge an
/// unlock: the name-pinned match rule (and the loop's own owner check) drop
/// it, while the real compositor's signal still gets through.
#[test]
fn a_forged_lock_changed_from_another_peer_is_ignored() {
    let Some(fake) = fake_compositor(
        "a_forged_lock_changed_from_another_peer_is_ignored",
        COMPOSITOR_CONTRACT_VERSION,
        false,
    ) else {
        return;
    };
    let wm = fake.client();

    let seen = Arc::new(Mutex::new(Vec::<bool>::new()));
    let sink = Arc::clone(&seen);
    let _handle = wm
        .subscribe_lock_changed(
            Box::new(|_| {}),
            Box::new(move |locked| {
                sink.lock().unwrap_or_else(|e| e.into_inner()).push(locked);
            }),
        )
        .expect("the client supports subscriptions");

    // Establish that the subscription is live with a legitimate locked=true.
    wait_until(
        &seen,
        |v| v.contains(&true),
        || fake.emit_lock_changed(1, true),
    );

    // A peer on the same bus, owning no compositor name, emits the exact
    // interface/path/member with locked=false. It must not reach the callback.
    let forger = zbus::blocking::connection::Builder::address(fake.bus.address.as_str())
        .expect("connect the forger")
        .build()
        .expect("build the forger connection");
    forger
        .emit_signal(
            None::<&str>,
            COMPOSITOR_PATH,
            COMPOSITOR_IFACE,
            "SessionLockChanged",
            &(2u64, false),
        )
        .expect("forge SessionLockChanged");
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        !seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&false),
        "a forged unlock must be ignored"
    );

    // The real compositor's unlocked signal is still delivered.
    wait_until(
        &seen,
        |v| v.last() == Some(&false),
        || fake.emit_lock_changed(3, false),
    );
}

/// A compositor advertising an older contract revision is flagged, and the
/// skew does not silently downgrade a real `IsLocked` answer to unlocked.
#[test]
fn an_older_contract_version_is_flagged_without_faking_an_unlock() {
    let Some(fake) = fake_compositor(
        "an_older_contract_version_is_flagged_without_faking_an_unlock",
        6,
        true,
    ) else {
        return;
    };
    let wm = fake.client();

    assert_eq!(wm.read_contract_version(), Ok(Some(6)));
    let complaint = wm
        .contract_mismatch()
        .expect("a v6 compositor must be flagged");
    assert!(
        complaint.contains("v6") && complaint.contains(&format!("v{COMPOSITOR_CONTRACT_VERSION}")),
        "mismatch should name both revisions: {complaint}"
    );
    assert_eq!(
        wm.lock_state(),
        LockState::Locked,
        "version skew must not turn a real lock into Unlocked"
    );

    // The pure comparison itself, both skew directions and the absent case.
    assert_eq!(
        version_mismatch(
            Some(COMPOSITOR_CONTRACT_VERSION),
            COMPOSITOR_CONTRACT_VERSION
        ),
        None
    );
    assert!(version_mismatch(Some(1), COMPOSITOR_CONTRACT_VERSION).is_some());
    assert!(version_mismatch(None, COMPOSITOR_CONTRACT_VERSION).is_some());

    // One that is gone says nothing of its age.
    fake.service
        .release_name(COMPOSITOR_BUS_NAME)
        .expect("release");
    wm.read_contract_version().expect_err("nobody is there");
}

/// Each time that it is subscribed, the first included, it is asked how things are.
// Mutation checks: ask for something else, or not at all.
#[test]
fn what_was_missed_of_the_lock_is_asked_for() {
    let test = "what_was_missed_of_the_lock_is_asked_for";
    let Some(fake) = fake_compositor(test, COMPOSITOR_CONTRACT_VERSION, true) else {
        return;
    };
    let address = fake.bus.address.clone();
    let conns = Arc::new(Mutex::new(Vec::<zbus::blocking::Connection>::new()));
    let opened = Arc::clone(&conns);
    let wm = ZbusWmClient::with_connections(move || {
        let conn = zbus::blocking::connection::Builder::address(address.as_str())?.build()?;
        opened.lock().unwrap().push(conn.clone());
        Ok(conn)
    })
    .expect("build the client");
    let (say, said) = std::sync::mpsc::channel();
    let heard = say.clone();
    let look = Box::new(move |screen| {
        let _ = say.send(Err(screen));
    });
    let on_change = Box::new(move |locked| {
        let _ = heard.send(Ok(locked));
    });
    let _handle = wm
        .subscribe_lock_changed(look, on_change)
        .expect("supported");
    let next = || said.recv_timeout(Duration::from_secs(10)).expect("nothing");
    let shown = LockScreen::Locked(LockScreenState::Shown);
    assert_eq!(next(), Err(shown));
    fake.emit_lock_changed(1, true);
    assert_eq!(next(), Ok(true));
    // The first connection is for calls.
    let subscribed = conns.lock().unwrap().remove(1);
    subscribed.close().expect("hang up");
    assert_eq!(next(), Err(shown));
    fake.emit_lock_changed(2, false);
    assert_eq!(next(), Ok(false));
}

/// A connection that the bus dropped is opened anew for the next call. If that takes long, a
/// call does not wait for it any longer than for an answer, but a later one has it.
// Mutation checks: keep the one that is gone; wait until there is another; open one for each
// call that fails.
#[test]
fn calls_go_on_after_the_bus_dropped_the_connection() {
    for takes in [Duration::ZERO, COMPOSITOR_CALL_TIMEOUT * 2] {
        let fake = match FakeCompositor::spawn(COMPOSITOR_CONTRACT_VERSION, true) {
            Ok(fake) => fake,
            Err(err) if err == NO_BUS => {
                eprintln!("LEXSKIP: {err}");
                return;
            }
            Err(err) => panic!("{err}"),
        };
        let conns = Arc::<Mutex<Vec<zbus::blocking::Connection>>>::default();
        let (opened, address) = (Arc::clone(&conns), fake.bus.address.clone());
        let client = ZbusWmClient::with_connections(move || {
            if !opened.lock().unwrap().is_empty() {
                std::thread::sleep(takes);
            }
            let bus = zbus::connection::Builder::address(address.as_str())?;
            let conn = icedtea_registry::bus::connect(bus, COMPOSITOR_CALL_TIMEOUT)?;
            opened.lock().unwrap().push(conn.clone());
            Ok(conn)
        })
        .expect("the client");
        assert_eq!(client.lock_state(), LockState::Locked);
        let first = conns.lock().unwrap()[0].clone();
        first.close().expect("cut");
        let started = Instant::now();
        let mut seen = client.lock_state();
        if !takes.is_zero() {
            assert_eq!(seen, LockState::Unreachable);
            let took = started.elapsed();
            assert!(took < COMPOSITOR_CALL_TIMEOUT * 3 / 2, "{took:?}");
            seen = client.lock_state();
            if seen == LockState::Unreachable {
                seen = client.lock_state();
            }
        }
        assert_eq!(seen, LockState::Locked, "{takes:?}");
        assert_eq!(client.lock_state(), LockState::Locked, "{takes:?}");
        std::thread::sleep(takes);
        assert_eq!(conns.lock().unwrap().len(), 2, "{takes:?}");
    }
}

/// The real one asks the bus who calls, and refuses who has left. So the session does not end
/// long after the user was told that it cannot be.
// Mutation check: ask over the connection that stays.
#[test]
fn nobody_waits_any_more_for_a_logout_that_was_given_up() {
    let Some(bus) = PrivateBus::spawn() else {
        eprintln!("LEXSKIP: a logout that was given up skipped — {NO_BUS}");
        return;
    };
    let (noted, is_there) = std::sync::mpsc::channel();
    let _service = zbus::blocking::connection::Builder::address(bus.address.as_str())
        .and_then(|b| b.name(COMPOSITOR_BUS_NAME))
        .and_then(|b| b.serve_at(COMPOSITOR_PATH, Hangs(noted)))
        .and_then(|b| b.build())
        .expect("a compositor");
    let wm = client_at(&bus.address).expect("build the client");
    assert!(!wm.quit());
    let is_there = is_there.recv_timeout(Duration::from_secs(20));
    assert!(!is_there.expect("it goes on"));
}
