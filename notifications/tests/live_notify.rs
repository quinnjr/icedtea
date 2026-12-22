//! A live D-Bus round-trip against the real `icedtea-notifications` binary
//! spawned as a subprocess on the real session bus -- the same posture as
//! `settings/tests/live_apply.rs` (spawns `icedtea-compositor`, not an
//! in-process harness) and `shell/tests/live_dbus.rs` (proves the real wire
//! members, not a mock). This is milestone N3's integration test: it drives
//! `Notify`/`CloseNotification`/`GetCapabilities`/`GetServerInformation`
//! (`org.freedesktop.Notifications`) and `GetActive`/`SetDoNotDisturb`/
//! `InvokeAction` (`org.icedtea.Notifications`) over a real `zbus`
//! connection and asserts on the real `NotificationClosed`/`ActionInvoked`
//! signals -- the coverage no unit test can give, since `service.rs`'s
//! `#[interface]` wiring (member names, signal shapes, bus-name-conflict
//! exit) is otherwise only checked by hand with `busctl`.
//!
//! Skipped (visibly) only when the session bus is unavailable or
//! `org.freedesktop.Notifications` is already owned (a real daemon --
//! mako, dunst, a stray previous instance, or another test run -- is
//! running).

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use icedtea_contract::{NOTIF_BUS_NAME, NOTIF_PATH, Notification, NotificationKey};
use zbus::blocking::Connection;
use zbus::zvariant::Value;

const ICEDTEA_IFACE: &str = "org.icedtea.Notifications";
/// How long to wait for the subprocess daemon to boot and claim the bus name.
const BOOT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long to wait for a signal that should fire promptly (well above any
/// scheduling jitter, well below "the daemon is actually stuck").
const SIGNAL_TIMEOUT: Duration = Duration::from_secs(5);

/// Kills the child daemon process when dropped -- including on a test
/// panic, via unwind -- so a failing assertion never leaks a process holding
/// `org.freedesktop.Notifications` into the next test run.
struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The directory this test binary itself was built into
/// (`target/<profile>/deps/`'s parent), which is also where cargo places
/// every workspace binary.
fn target_profile_dir() -> PathBuf {
    // Cargo's own answer: where a test executable sits relative to the
    // binaries is cargo's business and has changed between releases.
    std::path::Path::new(env!("CARGO_BIN_EXE_icedtea-notifications"))
        .parent()
        .expect("a built binary has a parent directory")
        .to_path_buf()
}

/// Path to the `icedtea-notifications` binary, building it first if this
/// profile directory doesn't have one yet.
fn daemon_binary() -> PathBuf {
    let bin = target_profile_dir().join("icedtea-notifications");
    if !bin.exists() {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
        let status = Command::new(cargo)
            .args(["build", "-p", "icedtea-notifications"])
            .status()
            .expect("failed to invoke cargo to build icedtea-notifications");
        assert!(
            status.success(),
            "cargo build -p icedtea-notifications failed"
        );
    }
    bin
}

/// Poll `org.freedesktop.DBus`'s `NameHasOwner` until `name` is owned or
/// `timeout` elapses.
fn wait_for_name_owner(conn: &Connection, name: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let owned = conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "NameHasOwner",
                &(name,),
            )
            .ok()
            .and_then(|reply| reply.body().deserialize::<bool>().ok())
            .unwrap_or(false);
        if owned {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Subscribe to a signal member on the notifications object and forward every
/// deserialized body onto a channel from a dedicated background thread --
/// lets the test `recv_timeout` for a specific signal without racing message
/// delivery against when it happens to start listening.
fn subscribe<T>(iface: &str, member: &'static str) -> mpsc::Receiver<T>
where
    T: for<'de> serde::Deserialize<'de> + zbus::zvariant::Type + Send + 'static,
{
    let conn = Connection::session().expect("session bus for signal subscription");
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(iface)
        .expect("interface")
        .path(NOTIF_PATH)
        .expect("path")
        .member(member)
        .expect("member")
        .build();
    let iter =
        zbus::blocking::MessageIterator::for_match_rule(rule, &conn, None).expect("subscribe");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for msg in iter.flatten() {
            if let Ok(body) = msg.body().deserialize::<T>() {
                let _ = tx.send(body);
            }
        }
    });
    rx
}

/// Call `member` of the standard interface, or of the icedtea one.
fn try_call<A>(
    conn: &Connection,
    iface: &str,
    member: &str,
    args: &A,
) -> zbus::Result<zbus::Message>
where
    A: serde::Serialize + zbus::zvariant::DynamicType,
{
    conn.call_method(Some(NOTIF_BUS_NAME), NOTIF_PATH, Some(iface), member, args)
}

fn call<A, R>(conn: &Connection, iface: &str, member: &str, args: &A) -> R
where
    A: serde::Serialize + zbus::zvariant::DynamicType,
    R: for<'de> serde::Deserialize<'de> + zbus::zvariant::Type,
{
    try_call(conn, iface, member, args)
        .unwrap_or_else(|err| panic!("{member} call failed: {err}"))
        .body()
        .deserialize()
        .unwrap_or_else(|err| panic!("{member} reply body did not deserialize: {err}"))
}

/// A call of the icedtea interface that answers nothing.
fn tell<A>(conn: &Connection, member: &str, args: &A)
where
    A: serde::Serialize + zbus::zvariant::DynamicType,
{
    try_call(conn, ICEDTEA_IFACE, member, args)
        .unwrap_or_else(|err| panic!("{member} call failed: {err}"));
}

fn close(conn: &Connection, id: u32) -> zbus::Result<zbus::Message> {
    try_call(conn, NOTIF_BUS_NAME, "CloseNotification", &(id,))
}

/// Notify with a default action.
fn notify(
    conn: &Connection,
    replaces_id: u32,
    hints: &[(&str, Value<'_>)],
    expire_timeout: i32,
) -> u32 {
    let hints: HashMap<&str, &Value<'_>> = hints.iter().map(|(k, v)| (*k, v)).collect();
    let actions = ["default", "Open"].as_slice();
    call(
        conn,
        NOTIF_BUS_NAME,
        "Notify",
        &(
            "app",
            replaces_id,
            "app-icon",
            "summary",
            "body",
            actions,
            hints,
            expire_timeout,
        ),
    )
}

/// The notification with this id, if it is active.
fn active(conn: &Connection, id: u32) -> Option<Notification> {
    let listed: Vec<Notification> = call(conn, ICEDTEA_IFACE, "GetActive", &());
    listed.into_iter().find(|n| n.key.id == id)
}

fn key(conn: &Connection, id: u32) -> NotificationKey {
    active(conn, id).expect("active").key
}

/// The first of the signals that `wanted` picks something from, within
/// `timeout`.
fn wait_for<T, R>(
    signals: &mpsc::Receiver<T>,
    timeout: Duration,
    mut wanted: impl FnMut(T) -> Option<R>,
) -> Option<R> {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if let Some(found) = wanted(signals.recv_timeout(left).ok()?) {
            return Some(found);
        }
    }
}

/// The reason code `id` is closed with, if it is within `timeout`.
fn closed(signals: &mpsc::Receiver<(u32, u32)>, id: u32, timeout: Duration) -> Option<u32> {
    wait_for(signals, timeout, |(closed, reason)| {
        (closed == id).then_some(reason)
    })
}

const CRITICAL: (&str, Value<'static>) = ("urgency", Value::U8(2));

#[test]
fn full_notify_lifecycle_over_the_real_bus() {
    let probe = match Connection::session() {
        Ok(c) => c,
        Err(err) => {
            eprintln!("SKIP: no session bus available ({err})");
            return;
        }
    };
    if wait_for_name_owner(&probe, NOTIF_BUS_NAME, Duration::from_millis(1)) {
        eprintln!(
            "SKIP: {NOTIF_BUS_NAME} is already owned -- a real notification daemon is running"
        );
        return;
    }

    let child = Command::new(daemon_binary())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn icedtea-notifications");
    let _guard = ChildGuard(child);

    assert!(
        wait_for_name_owner(&probe, NOTIF_BUS_NAME, BOOT_TIMEOUT),
        "icedtea-notifications never registered {NOTIF_BUS_NAME} within {BOOT_TIMEOUT:?}"
    );

    // Subscribe before triggering anything, so no signal can race ahead of
    // the listener.
    let closed_rx: mpsc::Receiver<(u32, u32)> = subscribe(NOTIF_BUS_NAME, "NotificationClosed");
    let action_rx: mpsc::Receiver<(u32, String)> = subscribe(NOTIF_BUS_NAME, "ActionInvoked");
    let dnd_rx: mpsc::Receiver<(bool,)> = subscribe(ICEDTEA_IFACE, "DoNotDisturbChanged");
    let added_rx: mpsc::Receiver<(NotificationKey,)> =
        subscribe(ICEDTEA_IFACE, "NotificationAdded");
    let removed_rx: mpsc::Receiver<(NotificationKey, u32)> =
        subscribe(ICEDTEA_IFACE, "NotificationRemoved");
    let added =
        |id: u32, timeout| wait_for(&added_rx, timeout, |(key,)| (key.id == id).then_some(key));
    let conn = Connection::session().expect("session bus");
    let set_dnd = |on: bool| {
        tell(&conn, "SetDoNotDisturb", &(on,));
        assert_eq!(dnd_rx.recv_timeout(SIGNAL_TIMEOUT), Ok((on,)));
        let now: bool = call(&conn, ICEDTEA_IFACE, "GetDoNotDisturb", &());
        assert_eq!(now, on);
    };

    // --- GetCapabilities / GetServerInformation literals ---
    let caps: Vec<String> = call(&conn, NOTIF_BUS_NAME, "GetCapabilities", &());
    assert_eq!(
        caps,
        [
            "actions",
            "body",
            "body-markup",
            "icon-static",
            "persistence"
        ]
    );
    let info: (String, String, String, String) =
        call(&conn, NOTIF_BUS_NAME, "GetServerInformation", &());
    assert_eq!(
        (&*info.0, &*info.1, &*info.3),
        ("icedtea-notifications", "icedtea", "1.2")
    );

    // --- Notify: a nonzero id, announced and listed under one key; closing it
    // says so (3), and only once. ---
    let id = notify(&conn, 0, &[], -1);
    assert_ne!(id, 0, "Notify must return a nonzero id");
    assert_eq!(added(id, SIGNAL_TIMEOUT), Some(key(&conn, id)));
    close(&conn, id).expect("CloseNotification call failed");
    assert_eq!(closed(&closed_rx, id, SIGNAL_TIMEOUT), Some(3));
    assert_eq!(active(&conn, id), None);
    assert!(close(&conn, id).is_err(), "the spec wants an error");

    // --- Every hint, as apps send them: the names of 1.1, numbers for
    // booleans, one no one knows, and a screenshot. ---
    let screenshot = (1200i32, 1000i32, 3600i32, false, 8i32, 3i32);
    let (w, h, stride, alpha, bits, channels) = screenshot;
    let pixels = vec![0x40u8; 3600 * 1000];
    let hints = [
        ("transient", Value::I32(1)),
        ("category", "im".into()),
        ("x-unknown", Value::from(vec![("a", 1u64)])),
        ("image_path", "/some/file.png".into()),
        (
            "icon_data",
            Value::from((w, h, stride, alpha, bits, channels, pixels)),
        ),
    ];
    let id = notify(&conn, 0, &hints, -1);
    let n = active(&conn, id).expect("active");
    assert!(n.transient);
    assert_eq!(n.category.as_deref(), Some("im"));
    assert_eq!(n.icon.names, ["/some/file.png", "app-icon"]);
    let pixels = n.icon.pixels.expect("the image");
    assert_eq!((pixels.width(), pixels.height()), (128, 107));
    assert!(
        pixels
            .rgba()
            .chunks(4)
            .all(|px| px == [0x40, 0x40, 0x40, 255])
    );

    // --- An expire_timeout expires it (1). ---
    let expiring = notify(&conn, 0, &[], 50);
    assert_eq!(closed(&closed_rx, expiring, SIGNAL_TIMEOUT), Some(1));

    // --- DND hides a normal one, unannounced and without letting it expire;
    // a critical one shows. Lifted, the hidden one shows and counts down. ---
    set_dnd(true);
    let hidden = notify(&conn, 0, &[], 150);
    let critical = notify(&conn, 0, &[CRITICAL], 0);
    assert!(added(critical, SIGNAL_TIMEOUT).is_some());
    assert!(added(hidden, Duration::from_millis(400)).is_none());
    assert!(active(&conn, critical).is_some());
    assert_eq!(active(&conn, hidden), None);
    set_dnd(false);
    assert!(added(hidden, SIGNAL_TIMEOUT).is_some());
    assert_eq!(closed(&closed_rx, hidden, SIGNAL_TIMEOUT), Some(1));

    // --- A replace under DND that turns a shown critical card into a
    // suppressed normal one takes the shown one from the active view. ---
    set_dnd(true);
    let shown = key(&conn, critical);
    assert_eq!(notify(&conn, critical, &[], 0), critical);
    let removed = wait_for(&removed_rx, SIGNAL_TIMEOUT, |(key, _)| {
        (key == shown).then_some(())
    });
    assert!(removed.is_some(), "its removal is announced");
    assert_eq!(active(&conn, critical), None);
    // --- DismissAll clears hidden ones too. ---
    tell(&conn, "DismissAll", &());
    assert_eq!(closed(&closed_rx, critical, SIGNAL_TIMEOUT), Some(2));
    set_dnd(false);

    // --- InvokeAction tells the app, and ends the notification (2) unless it
    // is resident. ---
    let invoke = |key: NotificationKey, label: &str| -> Vec<NotificationKey> {
        let action = ("default", label);
        call(&conn, ICEDTEA_IFACE, "InvokeAction", &(key, action))
    };
    for resident in [false, true] {
        let id = notify(&conn, 0, &[("resident", resident.into())], 0);
        let shown = key(&conn, id);
        let gone = invoke(shown, "Open");
        assert_eq!(gone, if resident { vec![] } else { vec![shown] });
        let invoked = action_rx.recv_timeout(SIGNAL_TIMEOUT);
        assert_eq!(invoked, Ok((id, "default".into())));
        if resident {
            assert!(active(&conn, id).is_some());
        } else {
            assert_eq!(closed(&closed_rx, id, SIGNAL_TIMEOUT), Some(2));
        }
    }

    // --- GetNotification returns one active card; Dismiss closes it as the
    // user's dismissal (2), also by the key it had before its app updated it.
    // So does an action, if it is there and says the same. Each answers with
    // the last version of a card that is gone. ---
    let get = |key: NotificationKey| -> Vec<Notification> {
        call(&conn, ICEDTEA_IFACE, "GetNotification", &(key,))
    };
    let one = notify(&conn, 0, &[], 0);
    let old = key(&conn, one);
    notify(&conn, one, &[], 0);
    let new = key(&conn, one);
    assert!(new > old);
    assert_eq!(invoke(old, "Delete"), []);
    assert!(get(old).is_empty());
    assert_eq!(get(new).len(), 1, "still there");
    let dismiss = |key: NotificationKey| -> NotificationKey {
        call(&conn, ICEDTEA_IFACE, "Dismiss", &(key,))
    };
    assert_eq!(dismiss(old), new);
    assert_eq!(closed(&closed_rx, one, SIGNAL_TIMEOUT), Some(2));
    assert!(get(new).is_empty());
    let one = notify(&conn, 0, &[], 0);
    let old = key(&conn, one);
    notify(&conn, one, &[], 0);
    let new = key(&conn, one);
    assert_eq!(invoke(old, "Open"), [new]);
    let invoked = action_rx.recv_timeout(SIGNAL_TIMEOUT);
    assert_eq!(invoked, Ok((one, "default".into())));
    assert_eq!(closed(&closed_rx, one, SIGNAL_TIMEOUT), Some(2));

    // --- HoldExpiry: a client's hold stops the clock, releasing it starts
    // it afresh, and leaving the bus releases it. The app that sent the
    // notification may not hold it. ---
    let hold = |by: &Connection, key: NotificationKey, on: bool| {
        try_call(by, ICEDTEA_IFACE, "HoldExpiry", &(key, on))
    };
    let shell = Connection::session().expect("session bus");
    let released = key(&conn, notify(&conn, 0, &[], 600));
    let orphaned = key(&conn, notify(&conn, 0, &[], 600));
    hold(&shell, released, true).expect("held");
    hold(&shell, orphaned, true).expect("held");
    // GetState: every part of the picture at once, the caller's own holds in
    // it and no one else's.
    type State = (
        bool,
        Vec<Notification>,
        Vec<NotificationKey>,
        Vec<NotificationKey>,
    );
    let (dnd, listed, hidden, held): State = call(&shell, ICEDTEA_IFACE, "GetState", &());
    assert!(!dnd && hidden.is_empty());
    for key in [released, orphaned] {
        assert!(listed.iter().any(|n| n.key == key));
    }
    assert_eq!(held, [released, orphaned]);
    let (.., held): State = call(&conn, ICEDTEA_IFACE, "GetState", &());
    assert!(held.is_empty(), "another client's holds are not its own");
    assert_eq!(
        closed(&closed_rx, released.id, Duration::from_millis(1200)),
        None,
        "held past its deadline"
    );
    hold(&shell, released, false).expect("released");
    assert_eq!(closed(&closed_rx, released.id, SIGNAL_TIMEOUT), Some(1));
    assert!(active(&conn, orphaned.id).is_some(), "still held");
    // Mutation check: drop `watch_holders` and it is kept for good.
    shell.close().expect("leaves the bus");
    assert_eq!(
        closed(&closed_rx, orphaned.id, SIGNAL_TIMEOUT),
        Some(1),
        "a holder that left the bus holds nothing"
    );
    let own = key(&conn, notify(&conn, 0, &[], 300));
    assert!(hold(&conn, own, true).is_err(), "not its own");
    assert_eq!(closed(&closed_rx, own.id, SIGNAL_TIMEOUT), Some(1));
}
