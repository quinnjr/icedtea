//! The production [`ZbusWmClient`] driven end to end against the project's
//! **real** headless compositor — the `icedtea-harness::Compositor` that runs
//! the production `Display`/`Runtime`/`Backend`/`State` wiring on a real
//! Wayland socket — rather than the hand-written stub `wm_bus.rs` uses.
//!
//! Two hermetic pieces are joined here:
//!
//! - a private `dbus-daemon` this test owns (never the developer's session
//!   bus), and
//! - the production `org.icedtea.Compositor` service
//!   ([`icedtea_compositor::dbus::spawn_service`]) wired to the harness
//!   compositor's own event stream and command queue, so `IsLocked`/`Quit`
//!   reach the live compositor and `SessionLockChanged` is the signal the real
//!   `State::session_lock_changed` emitted when a real `SessionLockClient`
//!   took/released the `ext_session_lock_manager_v1` lock.
//!
//! `spawn_service` hard-codes the *session* bus, so this test points
//! `DBUS_SESSION_BUS_ADDRESS` at its private daemon through a `Once` guard.
//! The client connects through the *production* `ZbusWmClient::new()` (not
//! the `with_connections` seam), so the env var is what routes it.
//!
//! Skips visibly (`LEXSKIP:`) only when no `dbus-daemon` exists, or the
//! harness compositor cannot create the headless wlroots backend at all; any
//! other boot failure is a real regression and fails the test. **CI must
//! provide `dbus-daemon` and a working headless wlroots.**

mod support;

use std::fmt::Debug;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_contract::{COMPOSITOR_BUS_NAME, COMPOSITOR_IFACE, COMPOSITOR_PATH, LockScreenState};
use icedtea_harness::{Compositor, SessionLockClient};
use icedtea_session::wm_client::{LockScreen, LockState, WmClient, ZbusWmClient};

/// Boot the harness compositor, or report the headless backend unavailable and
/// return `None`.
///
/// [`Compositor::spawn`] panics on any boot failure, and its boot thread
/// panics *before* the handshake, so the panic that reaches this thread is
/// only `"compositor thread never completed its boot handshake"` — the
/// `expect` that actually failed is lost with the thread. A scoped panic hook
/// records the real payload (this file is its own single-`#[test]` process, so
/// the global hook cannot race another test) so the failure can be classified
/// instead of assumed: only a boot that could not select the headless wlroots
/// backend is a visible skip, and every other boot panic is re-raised as the
/// regression it is.
fn spawn_or_skip(test: &str) -> Option<Compositor> {
    let recorded = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&recorded);
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned());
        if let Some(message) = message {
            sink.lock().unwrap_or_else(|e| e.into_inner()).push(message);
        }
    }));
    let booted = catch_unwind(AssertUnwindSafe(Compositor::spawn));
    std::panic::set_hook(previous);
    match booted {
        Ok(comp) => Some(comp),
        Err(payload) => {
            // `Backend::autocreate`'s `.expect("backend")` is the one boot
            // step that varies with how libwlroots was built; a wlroots
            // without the headless backend panics there and only there.
            let causes = recorded.lock().unwrap_or_else(|e| e.into_inner());
            if causes.iter().any(|cause| cause.starts_with("backend")) {
                eprintln!(
                    "{} {test} — harness compositor unavailable (no headless backend)",
                    support::SKIP_MARKER
                );
                None
            } else {
                // The boot thread's real cause would otherwise be lost behind
                // `spawn`'s generic handshake panic; surface it before
                // re-raising.
                for cause in causes.iter() {
                    eprintln!("harness compositor boot failed: {cause}");
                }
                resume_unwind(payload)
            }
        }
    }
}

/// Whether `seen` has recorded `expected`, polling up to `timeout`.
fn saw(seen: &Arc<Mutex<Vec<bool>>>, expected: bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&expected)
        {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// How long the first read may take, on a host that is too busy to answer sooner.
const STALL: Duration = Duration::from_secs(5);

/// Do a step, and tell what came of it and how long that took: it is shown if the test fails.
fn timed<T: Debug>(step: &str, does: impl FnOnce() -> T) -> T {
    let started = Instant::now();
    let result = does();
    eprintln!("{step}: {result:?} after {:?}", started.elapsed());
    result
}

/// Ask the compositor once, with more patience than the production client has: asked again, it
/// is woken again, which could hide that the first wake-up was lost. The output's first frames
/// may wake it as well, so what the test asks later is not retried.
fn first_answer() -> zbus::Result<(bool, u8)> {
    let bus = zbus::connection::Builder::session().method_timeout(2 * STALL);
    let reply = icedtea_bus::connect(bus)?.call_method(
        Some(COMPOSITOR_BUS_NAME),
        COMPOSITOR_PATH,
        Some(COMPOSITOR_IFACE),
        "LockScreen",
        &(),
    )?;
    reply.body().deserialize()
}

/// The lock state, asked for again for a while as long as there is no answer in time.
fn first_lock_state(wm: &ZbusWmClient) -> LockState {
    let started = Instant::now();
    loop {
        let state = timed("first lock_state", || wm.lock_state());
        if state != LockState::Unreachable || started.elapsed() >= STALL {
            return state;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

// Mutation checks: give the service another wake handle than that of the loop; pass on its
// commands two seconds late at first, which must not fail.
#[test]
fn zbus_wm_client_tracks_the_real_compositor_lock_state_and_signal() {
    const TEST: &str = "zbus_wm_client_tracks_the_real_compositor_lock_state_and_signal";

    // `Unreachable` and `None` hide the error, which the client logs.
    tracing_subscriber::fmt()
        .with_env_filter("warn,icedtea_session=debug")
        .with_ansi(false)
        .with_test_writer()
        .init();

    let Some(bus) = support::spawn() else {
        eprintln!("{} {TEST} — no dbus-daemon", support::SKIP_MARKER);
        return;
    };
    support::point_session_bus_at(&bus.address);

    let Some(comp) = spawn_or_skip(TEST) else {
        return;
    };

    // Serve the production interface on this private bus, fed by the *real*
    // compositor's event stream and command queue. It is handed a clone of the
    // loop's own registered wake writer, so every `IsLocked`/`Quit` it serves
    // nudges the real loop directly -- no companion thread needed. Keep the
    // returned connection alive for the whole test so the name stays owned.
    let (goes_on, quit) = crossbeam_channel::bounded(0);
    // It keeps the sender, as the real one does until it has quit.
    let (events, heard) = crossbeam_channel::unbounded();
    let said = comp.events.clone();
    let relay = std::thread::spawn(move || {
        for event in said {
            let _ = events.send(event);
        }
        events
    });
    let (_service, emitter) = icedtea_compositor::dbus::spawn_service(
        heard,
        comp.commands.clone(),
        quit,
        comp.wake_handle(),
    );

    let wm = ZbusWmClient::new().expect("production client opens the private session bus");

    let first = timed("first answer", first_answer);
    assert!(!first.expect("the real compositor answers").0);

    // Unlocked polarity, through the production client.
    assert_eq!(
        first_lock_state(&wm),
        LockState::Unlocked,
        "the real compositor starts unlocked"
    );
    assert!(!timed("is_locked", || wm.is_locked()));
    assert_eq!(
        timed("lock_screen", || wm.lock_screen()),
        LockScreen::Unlocked
    );

    // Subscribe before the transition. The subscription's async `AddMatch`
    // lands on the same ordered connection; a blocking call on it (plus a
    // short settle) pushes the `AddMatch` out ahead of the first emission.
    // The bounded retry is belt-and-braces for a heavily loaded host: each
    // missed cycle is repeated rather than silently passing, and the final
    // attempt's `false` is asserted against a cleared sink so it cannot be
    // satisfied by an earlier unlock.
    let seen = Arc::new(Mutex::new(Vec::<bool>::new()));
    let sink = Arc::clone(&seen);
    let _subscription = wm
        .subscribe_lock_changed(
            Box::new(|_| {}),
            Box::new(move |locked| {
                sink.lock().unwrap_or_else(|e| e.into_inner()).push(locked);
            }),
        )
        .expect("the production client supports subscriptions");
    let _ = timed("lock_state", || wm.lock_state());
    std::thread::sleep(Duration::from_millis(300));

    let mut observed = false;
    for cycle in 0..5 {
        let count = timed("lock_count", || wm.lock_count()).expect("a count");
        assert_eq!(count.locks, cycle);
        assert!(count.compositor.starts_with(':'), "{count:?}");
        // A real client takes the real compositor's session lock.
        let mut locker = SessionLockClient::spawn(&comp.socket);
        locker.lock();
        assert!(
            timed("wait_locked", || locker.wait_locked()),
            "the real compositor never reported the lock"
        );
        assert!(
            comp.session_locked(),
            "harness oracle disagrees with the client"
        );
        let within = Duration::from_millis(800);
        if !timed("locked signal", || saw(&seen, true, within)) {
            locker.unlock();
            continue;
        }

        // Locked polarity, through the production client.
        assert_eq!(
            timed("lock_state", || wm.lock_state()),
            LockState::Locked,
            "IsLocked must follow the real lock"
        );
        assert!(timed("is_locked", || wm.is_locked()));
        assert_eq!(
            timed("lock_screen", || wm.lock_screen()),
            LockScreen::Locked(LockScreenState::Shown)
        );

        // Clear first so the release assertion can only see this cycle's
        // `SessionLockChanged(false)`.
        seen.lock().unwrap_or_else(|e| e.into_inner()).clear();
        locker.unlock();
        let within = Duration::from_secs(2);
        assert!(
            timed("unlocked signal", || saw(&seen, false, within)),
            "no real SessionLockChanged(false) reached the client callback; saw {:?}",
            seen.lock().unwrap_or_else(|e| e.into_inner())
        );
        assert_eq!(
            timed("lock_state", || wm.lock_state()),
            LockState::Unlocked,
            "IsLocked must follow the real unlock"
        );
        assert!(!timed("is_locked", || wm.is_locked()));
        assert_eq!(
            timed("lock_count", || wm.lock_count()).map(|count| count.locks),
            Some(cycle + 1)
        );

        observed = true;
        break;
    }
    assert!(
        observed,
        "no real SessionLockChanged(true) reached the client callback after 5 lock cycles; saw {:?}",
        seen.lock().unwrap_or_else(|e| e.into_inner())
    );

    // Last, as it ends the compositor.
    let dir = tempfile::tempdir().expect("a directory");
    let logout = std::process::Command::new(env!("CARGO_BIN_EXE_icedtea-session"))
        .arg("logout")
        .env("XDG_RUNTIME_DIR", dir.path())
        .status();
    assert!(logout.expect("run it").success(), "it does not log out");

    drop(comp);
    let _events = relay.join().expect("the relay");
    drop(goes_on);
    emitter.join().expect("emitter thread");
}
