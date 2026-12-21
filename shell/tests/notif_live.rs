//! A live D-Bus round-trip between the shell's real `NotifierProxy` and the
//! real `icedtea-notifications` service. This is the coverage the
//! mock-based `notif.rs` tests deliberately avoid — and the exact thing that
//! hid the shipping bug where the shell called snake_case members while
//! zbus exposes PascalCase. The member-name pin tests in `notif_client.rs`
//! prove the constant strings appear in the daemon source; this test proves
//! the proxy sends them on the right interface with the right bodies: if
//! `CloseNotification` moved interfaces or an `(id,)` body became `(id,
//! key)`, this fails.
//!
//! Skipped (visibly) only when the session bus is unavailable or
//! `org.freedesktop.Notifications` is already owned (a real daemon — mako,
//! dunst, or a stray instance — is running).

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_contract::NOTIF_BUS_NAME;
use icedtea_notifications::service;
use icedtea_notifications::store::Store;
use icedtea_notifications::{expiry, store::HISTORY_MAX};
use icedtea_shell::bus_link::{Bus, CALL_TIMEOUT};
use icedtea_shell::notif_client::{NotifUpdate, NotifierCommands, NotifierProxy, Unreachable};

/// A proxy for the daemon on `bus`, connecting, and what it reports.
fn connect(bus: Bus) -> (NotifierProxy, Receiver<NotifUpdate>) {
    let (tx, rx) = channel();
    let proxy = NotifierProxy::new(bus, tx);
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
    let store = Arc::new(Mutex::new(Store::new(HISTORY_MAX)));
    let (chg_tx, chg_rx) = crossbeam_channel::unbounded();
    let (tick_tx, tick_rx) = crossbeam_channel::unbounded();
    std::thread::spawn({
        let store = store.clone();
        let chg_tx = chg_tx.clone();
        move || expiry::run(store, tick_rx, chg_tx)
    });

    let _daemon = match service::spawn(store, chg_tx, chg_rx, tick_tx) {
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

    // DND round-trips through the daemon flag, not just the mock.
    proxy.set_dnd(true);
    assert_eq!(proxy.get_dnd(), Some(true));

    // A card posted while DND is on stays out of the active set but the
    // daemon still answers for it; the proxy's GetActive proves the member
    // and interface are right.
    let id = notify(
        &zbus::blocking::Connection::session().expect("session bus"),
        "live card",
    );
    let active = proxy.get_active().expect("GetActive must succeed");
    assert!(
        !active.iter().any(|n| n.id == id),
        "DND-suppressed card must not be active"
    );

    proxy.set_dnd(false);
    assert_eq!(proxy.get_dnd(), Some(false));
    let active = proxy.get_active().expect("GetActive must succeed");
    assert!(active.iter().any(|n| n.id == id));

    // A hold stops the daemon's clock for the card, and releasing it starts
    // it again: with neither, the deadline would stay as it was.
    let deadline = || {
        proxy
            .get_notification(id)
            .expect("reachable")
            .expect("live")
            .expire_at_ms
    };
    assert!(deadline().is_some());
    proxy.hold_expiry(id, true);
    assert_eq!(deadline(), None, "held");
    proxy.hold_expiry(id, false);
    assert!(deadline().is_some(), "counting again");
    // All of it at once: DND, what is active, what DND hides, what we hold.
    proxy.hold_expiry(id, true);
    let state = proxy.get_state().expect("GetState must succeed");
    assert!(!state.dnd && state.active.iter().any(|n| n.id == id));
    assert_eq!((state.hidden, state.held), (Some(Vec::new()), vec![id]));
    proxy.hold_expiry(id, false);
    proxy.set_dnd(true);
    let state = proxy.get_state().expect("GetState must succeed");
    assert!(state.dnd && state.active.is_empty() && state.held.is_empty());
    let hidden = state.hidden.expect("this daemon can say");
    assert_eq!(hidden.iter().map(|(id, _)| *id).collect::<Vec<_>>(), [id]);
    proxy.set_dnd(false);

    // Actions and dismissal reach the service: invoking the default action
    // on a non-resident card removes it (daemon `invoke_action` semantics).
    proxy.invoke_action(id, "default");
    let active = proxy.get_active().expect("GetActive must succeed");
    assert!(!active.iter().any(|n| n.id == id));

    // Close-by-id works too, and the closed card lands in GetHistory (the
    // daemon's closed ring) — proving both members at once.
    let id2 = notify(
        &zbus::blocking::Connection::session().expect("session bus"),
        "second card",
    );
    proxy.close_notification(id2);
    let active = proxy.get_active().expect("GetActive must succeed");
    assert!(!active.iter().any(|n| n.id == id2));
    let history = proxy.get_history().expect("GetHistory must succeed");
    assert!(history.iter().any(|n| n.id == id2));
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
struct Listing(Vec<icedtea_contract::Notification>);

#[zbus::interface(name = "org.icedtea.Notifications")]
impl Listing {
    fn get_active(&self) -> Vec<icedtea_contract::Notification> {
        self.0.clone()
    }
}

fn listing(bus: &PrivateBus, id: u32) -> zbus::blocking::Connection {
    bus.builder()
        .serve_at(icedtea_contract::NOTIF_PATH, Listing(vec![old_card(id)]))
        .expect("serve")
        .name(NOTIF_BUS_NAME)
        .expect("name")
        .build()
        .expect("the daemon connects")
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
        let cards = proxy.get_active()?;
        Some(cards.iter().map(|n| n.id).collect::<Vec<_>>())
    };

    // Connected, and no daemon yet.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(updates.try_recv().ok(), None, "nothing to say");
    assert_eq!(active(&proxy), None);
    assert_eq!(proxy.get_history(), None);
    assert_eq!(proxy.get_dnd(), None);
    assert_eq!(proxy.get_state(), Err(Unreachable));
    assert_eq!(
        proxy.get_notification(7),
        Err(Unreachable),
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
            &(id,),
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
        Ok(NotifUpdate::Added(9))
    );
}

/// An older daemon, still running after an upgrade restarted the shell: it
/// has `GetActive`, `GetDoNotDisturb` and the standard `CloseNotification`,
/// but none of `GetState`, `GetNotification` and `Dismiss`.
#[derive(Default)]
struct OldDaemon {
    dnd: std::sync::atomic::AtomicBool,
    /// DND is toggled right after the next read of the active set.
    toggle: Arc<std::sync::atomic::AtomicBool>,
}

#[zbus::interface(name = "org.icedtea.Notifications")]
impl OldDaemon {
    fn get_active(&self) -> Vec<icedtea_contract::Notification> {
        use std::sync::atomic::Ordering::SeqCst;
        if self.toggle.swap(false, SeqCst) {
            self.dnd.fetch_xor(true, SeqCst);
        }
        vec![old_card(7), old_card(9)]
    }
    fn get_do_not_disturb(&self) -> bool {
        self.dnd.load(std::sync::atomic::Ordering::SeqCst)
    }
}

struct OldStandard {
    closed: Arc<Mutex<Vec<u32>>>,
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl OldStandard {
    fn close_notification(&self, id: u32) {
        if let Ok(mut closed) = self.closed.lock() {
            closed.push(id);
        }
    }
}

fn old_card(id: u32) -> icedtea_contract::Notification {
    icedtea_contract::Notification {
        id,
        app_name: "old".into(),
        icon: icedtea_contract::IconSource::None,
        summary: format!("card {id}"),
        body: String::new(),
        actions: Vec::new(),
        urgency: icedtea_contract::Urgency::Normal,
        category: None,
        resident: false,
        transient: false,
        created_at_ms: 1,
        expire_at_ms: None,
        suppressed: false,
    }
}

/// The proxy against an older daemon: a card it cannot fetch by id is read
/// from the active set, and a dismissal it has no method for is sent as a
/// close, instead of new popups silently stopping and dismissed cards
/// coming back.
#[test]
fn the_proxy_falls_back_on_an_older_daemon() {
    let Some(bus) = PrivateBus::new("old") else {
        return;
    };
    let closed = Arc::new(Mutex::new(Vec::new()));
    let old = OldDaemon::default();
    let toggle = Arc::clone(&old.toggle);
    let _daemon = bus
        .builder()
        .serve_at(icedtea_contract::NOTIF_PATH, old)
        .expect("serve the extension interface")
        .serve_at(
            icedtea_contract::NOTIF_PATH,
            OldStandard {
                closed: closed.clone(),
            },
        )
        .expect("serve the standard interface")
        .name(NOTIF_BUS_NAME)
        .expect("name")
        .build()
        .expect("old daemon connects");
    let (proxy, updates) = connect(Bus::At(bus.address()));
    wait_for(&updates, &NotifUpdate::Up);

    let card = proxy.get_notification(9);
    let unknown = proxy.get_notification(8);
    // Nothing to fall back to: the calls just do nothing.
    proxy.hold_expiry(9, true);
    proxy.dismiss(7);
    let state = proxy.get_state().expect("read in parts");
    // DND toggled between the parts: they are of two moments, so no state.
    toggle.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(proxy.get_state(), Err(Unreachable));
    let toggled = proxy.get_state().expect("settled again");
    // A read drains the command queue, so the dismissal has been answered.
    let got = closed.lock().map(|c| c.clone()).unwrap_or_default();
    assert_eq!(
        card.map(|c| c.map(|c| c.id)),
        Ok(Some(9)),
        "fetched from the active set"
    );
    assert_eq!(unknown, Ok(None), "an id the active set lacks is gone");
    assert_eq!(state.active.len(), 2);
    assert_eq!(
        state.hidden, None,
        "it cannot say, which is not an empty list"
    );
    assert_eq!((state.dnd, toggled.dnd), (false, true));
    assert_eq!(got, vec![7], "the dismissal reaches the daemon as a close");
    assert_eq!(
        updates.try_recv().ok(),
        None,
        "a missing method is an answer"
    );
}

/// A daemon that owns the name and never answers.
struct StuckDaemon;

#[zbus::interface(name = "org.icedtea.Notifications")]
impl StuckDaemon {
    async fn get_active(&self) -> Vec<icedtea_contract::Notification> {
        std::future::pending().await
    }
    async fn hold_expiry(&self, _id: u32, _hold: bool) {
        std::future::pending().await
    }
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
    let _daemon = bus
        .builder()
        .serve_at(icedtea_contract::NOTIF_PATH, StuckDaemon)
        .expect("serve")
        .name(NOTIF_BUS_NAME)
        .expect("name")
        .build()
        .expect("stuck daemon connects");
    let (proxy, updates) = connect(Bus::At(bus.address()));
    wait_for(&updates, &NotifUpdate::Up);
    let started = Instant::now();
    proxy.hold_expiry(7, true);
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
        let _ = tx.send(proxy.get_active());
    });
    let read = rx.recv_timeout(CALL_TIMEOUT + Duration::from_secs(10));
    assert_eq!(read, Ok(None), "the read must give up, not hang");
}
