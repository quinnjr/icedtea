//! A live D-Bus round-trip between the shell's real `NotifierProxy` and the
//! real `icedtea-notifications` service. This is the coverage the
//! mock-based `notif.rs` tests deliberately avoid — and the exact thing that
//! hid the shipping bug where the shell called snake_case members while
//! zbus exposes PascalCase. The member-name pin tests in `notif_client.rs`
//! prove the constant strings appear in the daemon source; this test proves
//! the proxy sends them on the right interface with the right bodies.
//!
//! Skipped (visibly) only when the session bus is unavailable or
//! `org.freedesktop.Notifications` is already owned (a real daemon — mako,
//! dunst, or a stray instance — is running).

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_contract::{
    MAX_NOTIFICATIONS, NOTIF_BUS_NAME, Notification, NotificationAction, NotificationKey,
};
use icedtea_notifications::store::Store;
use icedtea_notifications::{expiry, service};
use icedtea_shell::bus_link::{Bus, CALL_TIMEOUT};
use icedtea_shell::notif_client::{
    NotifUpdate, NotifierCommands, NotifierProxy, ReadError, Snapshot, mk_test_notification,
    test_key,
};

/// A proxy for the daemon on `bus`, connecting, and what it reports.
fn connect(bus: Bus) -> (NotifierProxy, Receiver<NotifUpdate>) {
    let (tx, rx) = channel();
    let proxy = NotifierProxy::new(bus, tx).expect("a thread");
    proxy.connect().expect("a thread");
    (proxy, rx)
}

/// Wait for `update`; whatever comes before it is passed over.
fn wait_for(updates: &Receiver<NotifUpdate>, update: &NotifUpdate) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match updates.recv_timeout(left) {
            Ok(got) if got == *update => return,
            Ok(_) => {}
            Err(err) => panic!("no {update:?}: {err}"),
        }
    }
}

/// The action of [`notify`]'s cards.
fn open_action() -> NotificationAction {
    NotificationAction {
        key: "default".into(),
        label: "Open".into(),
    }
}

/// Wait for each of `these`, in whatever order.
fn wait_for_all(updates: &Receiver<NotifUpdate>, mut these: Vec<NotifUpdate>) {
    while !these.is_empty() {
        match updates.recv_timeout(Duration::from_secs(20)) {
            Ok(got) => these.retain(|update| *update != got),
            Err(err) => panic!("no {these:?}: {err}"),
        }
    }
}

fn notify(conn: &zbus::blocking::Connection, summary: &str) -> u32 {
    let reply = conn
        .call_method(
            Some(NOTIF_BUS_NAME),
            icedtea_contract::NOTIF_PATH,
            Some("org.freedesktop.Notifications"),
            "Notify",
            &(
                "live-test",
                0u32,
                "",
                summary,
                "body",
                vec!["default".to_string(), "Open".to_string()],
                HashMap::<String, zbus::zvariant::OwnedValue>::new(),
                50_000i32,
            ),
        )
        .expect("Notify call failed");
    reply
        .body()
        .deserialize::<u32>()
        .expect("Notify reply is the id")
}

#[test]
fn notifier_proxy_commands_reach_the_real_service() {
    let store = Arc::new(Mutex::new(Store::new(MAX_NOTIFICATIONS)));
    let (chg_tx, chg_rx) = crossbeam_channel::unbounded();
    let (wake, woken) = crossbeam_channel::bounded(1);
    std::thread::spawn({
        let store = store.clone();
        let chg_tx = chg_tx.clone();
        move || expiry::run(store, woken, chg_tx)
    });

    let _daemon = match service::spawn(store, chg_tx, chg_rx, wake) {
        Ok(conn) => conn,
        Err(err) => {
            // SKIP only for environmental conditions (no bus, name taken by
            // a real daemon). Any other spawn failure is a service bug and
            // must fail — and CI sets NOTIF_LIVE_MUST_RUN=1 so even an
            // environmental skip fails loudly instead of passing vacuously.
            let must_run = std::env::var("NOTIF_LIVE_MUST_RUN").is_ok();
            let no_bus = format!("{err:?}").contains("No such file")
                || format!("{err:?}").contains("Connection refused");
            let environmental = matches!(
                err,
                icedtea_notifications::service::SpawnError::NameTaken(_)
            ) || no_bus;
            if must_run || !environmental {
                panic!("live notification service failed to spawn: {err:?}");
            }
            eprintln!(
                "SKIP: cannot register {NOTIF_BUS_NAME} ({err:?}) -- bus down or a daemon is running"
            );
            return;
        }
    };

    let (proxy, updates) = connect(Bus::Session);
    wait_for(&updates, &NotifUpdate::Up);

    let conn = zbus::blocking::Connection::session().expect("session bus");
    let state = || proxy.get_state().expect("GetState must succeed");

    // A card posted while DND is on is hidden, and shows once that lifts.
    proxy.set_dnd(true);
    let id = notify(&conn, "live card");
    let Snapshot {
        dnd,
        active,
        hidden,
        held,
    } = state();
    assert!(dnd && active.is_empty() && held.is_empty());
    let [key] = hidden[..] else {
        panic!("one hidden card: {hidden:?}");
    };
    assert_eq!(key.id, id);
    assert_eq!(proxy.get_notification(key), Ok(None), "hidden");
    proxy.set_dnd(false);
    wait_for(&updates, &NotifUpdate::Added(key));

    // A hold stops the daemon's clock for the card, and releasing it starts
    // it again: with neither, the deadline would stay as it was.
    let card = || {
        proxy
            .get_notification(key)
            .expect("reachable")
            .expect("live")
    };
    assert!(card().expire_at_ms.is_some());
    proxy.hold_expiry(key, true);
    assert_eq!(card().expire_at_ms, None, "held");
    assert_eq!(
        state(),
        Snapshot {
            dnd: false,
            active: vec![card()],
            hidden: Vec::new(),
            held: vec![key],
        }
    );
    proxy.hold_expiry(key, false);
    assert!(card().expire_at_ms.is_some(), "counting again");

    // Actions and dismissal reach the service, and end the card; what is
    // meant for one it does not have, by the same id, does not. Either way the
    // answer says what has ended; or that the card is still there, if it has no
    // such action.
    //
    // Mutation check: keep any of the answers in `NotifierProxy` to itself.
    let stranger = NotificationKey {
        instance: !key.instance,
        ..key
    };
    proxy.invoke_action(stranger, &open_action());
    proxy.dismiss(stranger);
    let last = NotificationKey {
        seq: u64::MAX,
        ..stranger
    };
    for _ in 0..2 {
        wait_for(&updates, &NotifUpdate::Ended(last));
    }
    let other = NotificationAction {
        label: "Delete".into(),
        ..open_action()
    };
    proxy.invoke_action(key, &other);
    wait_for(&updates, &NotifUpdate::ActionLost(key));
    assert_eq!(state().active.len(), 1);
    let gone = |key| vec![NotifUpdate::Removed(key), NotifUpdate::Ended(key)];
    proxy.invoke_action(key, &open_action());
    wait_for_all(&updates, gone(key));
    let second = notify(&conn, "second card");
    let second = state()
        .active
        .iter()
        .map(|n| n.key)
        .find(|k| k.id == second);
    proxy.dismiss(second.expect("active"));
    wait_for_all(&updates, gone(second.expect("active")));
    assert!(state().active.is_empty());
    let history = proxy.get_history().expect("GetHistory must succeed");
    let history: Vec<_> = history.iter().map(|n| n.key).collect();
    assert_eq!(history, [key, second.expect("active")]);
}

/// A message bus of the test's own, which it can stop and start again at the
/// same address.
struct PrivateBus {
    dir: std::path::PathBuf,
    bus: Option<std::process::Child>,
}

impl PrivateBus {
    /// `None` (a visible skip) only where there is no `dbus-daemon` and
    /// `NOTIF_LIVE_MUST_RUN` is not set.
    fn new(name: &str) -> Option<Self> {
        let dir = std::env::temp_dir().join(format!("icedtea-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a directory for the socket");
        let mut bus = PrivateBus { dir, bus: None };
        if let Err(err) = bus.start() {
            assert!(
                std::env::var("NOTIF_LIVE_MUST_RUN").is_err(),
                "NOTIF_LIVE_MUST_RUN=1 but dbus-daemon is unavailable: {err:?}"
            );
            eprintln!("SKIP: dbus-daemon unavailable ({err:?})");
            return None;
        }
        Some(bus)
    }

    fn address(&self) -> String {
        format!("unix:path={}", self.dir.join("bus").display())
    }

    fn start(&mut self) -> std::io::Result<()> {
        use std::io::BufRead as _;
        let _ = std::fs::remove_file(self.dir.join("bus"));
        let mut bus = std::process::Command::new("dbus-daemon")
            .args(["--session", "--print-address=1", "--nofork"])
            .arg(format!("--address={}", self.address()))
            // Where it looks for programs to start for a name.
            .env("XDG_DATA_HOME", &self.dir)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        // It prints its address once it listens.
        let stdout = bus.stdout.take().expect("piped stdout");
        self.bus = Some(bus);
        let mut line = String::new();
        std::io::BufReader::new(stdout).read_line(&mut line)?;
        assert!(line.starts_with("unix:"), "the bus did not start: {line:?}");
        Ok(())
    }

    fn stop(&mut self) {
        if let Some(mut bus) = self.bus.take() {
            let _ = bus.kill();
            let _ = bus.wait();
        }
    }

    fn builder(&self) -> zbus::blocking::connection::Builder<'static> {
        zbus::blocking::connection::Builder::address(self.address().as_str())
            .expect("the address parses")
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        self.stop();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A daemon that lists the cards it was given.
struct Listing(Vec<Notification>);

#[zbus::interface(name = "org.icedtea.Notifications")]
impl Listing {
    fn get_state(
        &self,
    ) -> (
        bool,
        Vec<Notification>,
        Vec<NotificationKey>,
        Vec<NotificationKey>,
    ) {
        (false, self.0.clone(), Vec::new(), Vec::new())
    }
}

fn listing(bus: &PrivateBus, id: u32) -> zbus::blocking::Connection {
    bus.builder()
        .serve_at(
            icedtea_contract::NOTIF_PATH,
            Listing(vec![mk_test_notification("app", id)]),
        )
        .expect("serve")
        .name(NOTIF_BUS_NAME)
        .expect("name")
        .build()
        .expect("the daemon connects")
}

/// Another daemon on the name: its answer is told apart from none.
///
/// Mutation check: take every error for `Unreachable`.
#[test]
fn a_daemon_without_our_interface_is_known_for_one() {
    /// The object is there, or not; the interface never is.
    struct Other;
    #[zbus::interface(name = "org.freedesktop.Notifications")]
    impl Other {}
    let Some(bus) = PrivateBus::new("foreign") else {
        return;
    };
    let (proxy, updates) = connect(Bus::At(bus.address()));
    for path in [icedtea_contract::NOTIF_PATH, "/elsewhere"] {
        let other = bus
            .builder()
            .serve_at(path, Other)
            .expect("serve")
            .name(NOTIF_BUS_NAME)
            .expect("name")
            .build()
            .expect("the daemon connects");
        wait_for(&updates, &NotifUpdate::Up);
        assert_eq!(proxy.get_state(), Err(ReadError::Unsupported), "{path}");
        proxy.invoke_action(test_key(7), &open_action());
        wait_for(&updates, &NotifUpdate::ActionLost(test_key(7)));
        other.close().expect("leaves the bus");
        wait_for(&updates, &NotifUpdate::Down);
    }
}

/// No click, and no read, has the bus start a daemon: it would be whichever is
/// installed. A click that reaches no one is said to be lost.
///
/// Mutation check: have `invoke_action` keep its failure to itself.
#[test]
fn a_click_starts_no_daemon() {
    let Some(bus) = PrivateBus::new("activation") else {
        return;
    };
    let services = bus.dir.join("dbus-1/services");
    std::fs::create_dir_all(&services).expect("a directory for it");
    let started = bus.dir.join("started");
    let service = format!(
        "[D-BUS Service]\nName={NOTIF_BUS_NAME}\nExec=/usr/bin/touch {}\n",
        started.display()
    );
    std::fs::write(services.join("other.service"), service).expect("written");
    // (The bus would have a caller wait minutes for a program to take the name.)
    let builder = bus.builder().method_timeout(Duration::from_secs(1));
    let other = builder.build().expect("connects");
    let reload = || {
        let bus = Some("org.freedesktop.DBus");
        let path = "/org/freedesktop/DBus";
        other.call_method(bus, path, bus, "ReloadConfig", &())
    };
    reload().expect("the bus knows of it");
    let (proxy, updates) = connect(Bus::At(bus.address()));
    let daemon = listing(&bus, 7);
    wait_for(&updates, &NotifUpdate::Up);
    daemon.close().expect("leaves the bus");
    wait_for(&updates, &NotifUpdate::Down);
    proxy.invoke_action(test_key(7), &open_action());
    wait_for(&updates, &NotifUpdate::ActionLost(test_key(7)));
    assert_eq!(proxy.get_state(), Err(ReadError::Unreachable));
    std::thread::sleep(Duration::from_millis(500));
    assert!(!started.exists(), "the bus started another daemon");
    // It would have, for the asking.
    let _ = other.call_method(Some(NOTIF_BUS_NAME), "/", None::<&str>, "Nothing", &());
    let deadline = Instant::now() + Duration::from_secs(10);
    while !started.exists() {
        assert!(Instant::now() < deadline, "the service file is not used");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Who a call was sent to: a name, or the process it was meant for.
struct Addressed(std::sync::mpsc::Sender<String>);

#[zbus::interface(name = "org.icedtea.Notifications")]
impl Addressed {
    fn invoke_action(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        _key: NotificationKey,
        _action: NotificationAction,
    ) -> Vec<NotificationKey> {
        let to = header.destination().map(ToString::to_string);
        let _ = self.0.send(to.unwrap_or_default());
        Vec::new()
    }
}

/// The daemon can go between a look at who it is and the call. So it is not
/// the name that is called, which the bus would start a program for.
///
/// Mutation check: have `Line::call` address the name.
#[test]
fn a_call_is_for_the_daemon_that_is_there() {
    let Some(bus) = PrivateBus::new("addressed") else {
        return;
    };
    let (tx, to) = std::sync::mpsc::channel();
    let daemon = bus
        .builder()
        .serve_at(icedtea_contract::NOTIF_PATH, Addressed(tx))
        .expect("serve")
        .name(NOTIF_BUS_NAME)
        .expect("name")
        .build()
        .expect("connects");
    let (proxy, updates) = connect(Bus::At(bus.address()));
    wait_for(&updates, &NotifUpdate::Up);
    proxy.invoke_action(test_key(7), &open_action());
    let to = to.recv_timeout(Duration::from_secs(10)).expect("called");
    assert_eq!(Some(to), daemon.unique_name().map(ToString::to_string));
}

/// Mutation check: have `BusLink::command` say nothing of one it dropped.
#[test]
fn an_action_there_is_no_room_for_is_lost_at_once() {
    let Some(bus) = PrivateBus::new("full") else {
        return;
    };
    let _daemon = stuck(&bus);
    let (proxy, updates) = connect(Bus::At(bus.address()));
    wait_for(&updates, &NotifUpdate::Up);
    let started = Instant::now();
    for _ in 0..1000 {
        proxy.hold_expiry(test_key(8), true);
    }
    proxy.invoke_action(test_key(7), &open_action());
    wait_for(&updates, &NotifUpdate::ActionLost(test_key(7)));
    assert!(started.elapsed() < CALL_TIMEOUT, "it waited its turn");
}

/// One proxy through everything that can become of its daemon and its bus.
/// While no one owns the name every read says so, instead of answering with an
/// empty set (which would clear the stack).
///
/// Mutation check: in `Line::listen`, take a missing owner for an error, or
/// ignore `Heard::Owner`.
#[test]
fn the_proxy_finds_the_daemon_again_whatever_was_lost() {
    let Some(mut bus) = PrivateBus::new("recovery") else {
        return;
    };
    let (proxy, updates) = connect(Bus::At(bus.address()));
    let active = |proxy: &NotifierProxy| {
        let state = proxy.get_state().ok()?;
        Some(state.active.iter().map(|n| n.key.id).collect::<Vec<_>>())
    };

    // Connected, and no daemon yet.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(updates.try_recv().ok(), None, "nothing to say");
    assert_eq!(active(&proxy), None);
    assert_eq!(proxy.get_history(), None);
    assert_eq!(proxy.get_state(), Err(ReadError::Unreachable));
    assert_eq!(
        proxy.get_notification(test_key(7)),
        Err(ReadError::Unreachable),
        "not the same as a card that is gone"
    );

    // One starts: known at once, not after some pause.
    let started = Instant::now();
    let first = listing(&bus, 7);
    wait_for(&updates, &NotifUpdate::Up);
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(active(&proxy), Some(vec![7]));

    // It goes, and another comes.
    first.close().expect("leaves the bus");
    wait_for(&updates, &NotifUpdate::Down);
    assert_eq!(active(&proxy), None);
    let second = listing(&bus, 8);
    wait_for(&updates, &NotifUpdate::Up);
    assert_eq!(active(&proxy), Some(vec![8]));

    // The bus itself goes. A command meanwhile gets no answer, and says so.
    bus.stop();
    drop(second);
    wait_for(&updates, &NotifUpdate::Down);
    assert_eq!(active(&proxy), None);
    proxy.set_dnd(true);
    wait_for(&updates, &NotifUpdate::Stale);
    bus.start().expect("starts again");
    let third = listing(&bus, 9);
    wait_for(&updates, &NotifUpdate::Up);
    assert_eq!(active(&proxy), Some(vec![9]), "over the new connection");
    // As are its signals; no one else's are.
    let added = |conn: &zbus::blocking::Connection, id: u32| {
        conn.emit_signal(
            None::<&str>,
            icedtea_contract::NOTIF_PATH,
            "org.icedtea.Notifications",
            "NotificationAdded",
            &(test_key(id),),
        )
        .expect("sent");
    };
    let impostor = bus.builder().build().expect("connects");
    added(&impostor, 66);
    // (A round trip: the bus has passed the impostor's on, or not, by now.)
    let _ = impostor.call_method(Some(NOTIF_BUS_NAME), "/", None::<&str>, "Nothing", &());
    added(&third, 9);
    assert_eq!(
        updates.recv_timeout(Duration::from_secs(10)),
        Ok(NotifUpdate::Added(test_key(9)))
    );
}

/// A daemon that owns the name and never answers.
struct StuckDaemon;

#[zbus::interface(name = "org.icedtea.Notifications")]
impl StuckDaemon {
    async fn get_history(&self) -> Vec<Notification> {
        std::future::pending().await
    }
    async fn hold_expiry(&self, _key: NotificationKey, _hold: bool) {
        std::future::pending().await
    }
}

fn stuck(bus: &PrivateBus) -> zbus::blocking::Connection {
    bus.builder()
        .serve_at(icedtea_contract::NOTIF_PATH, StuckDaemon)
        .expect("serve")
        .name(NOTIF_BUS_NAME)
        .expect("name")
        .build()
        .expect("stuck daemon connects")
}

/// A call to a daemon that never answers gives up after `CALL_TIMEOUT`;
/// without one it would hold the calling thread for the rest of the session.
/// Whether a command was carried out is then not known, and said to be.
///
/// Mutation check: drop `method_timeout` from `Line::listen`; neither ever
/// returns. Or have `Line::obey` keep the failure to itself.
#[test]
fn calls_to_a_stuck_daemon_give_up() {
    let Some(bus) = PrivateBus::new("stuck") else {
        return;
    };
    let _daemon = stuck(&bus);
    let (proxy, updates) = connect(Bus::At(bus.address()));
    wait_for(&updates, &NotifUpdate::Up);
    let started = Instant::now();
    proxy.hold_expiry(test_key(7), true);
    assert_eq!(
        updates.recv_timeout(CALL_TIMEOUT + Duration::from_secs(10)),
        Ok(NotifUpdate::Stale)
    );
    assert!(
        started.elapsed() >= CALL_TIMEOUT,
        "it was the timeout, not an error: {:?}",
        started.elapsed()
    );
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let _ = tx.send(proxy.get_history());
    });
    let read = rx.recv_timeout(CALL_TIMEOUT + Duration::from_secs(10));
    assert_eq!(read, Ok(None), "the read must give up, not hang");
}
