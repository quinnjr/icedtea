//! Hermetic coverage for the `ConfigReloaded` signal watcher
//! (`settings/src/ipc/reload.rs`): the `MatchRule` (interface + path), the
//! `member.as_str() == "ConfigReloaded"` filter, and the
//! `ReloadRequest`-free path that turns a matching signal into
//! `Msg::ConfigReloaded` on the inbox.
//!
//! It mirrors `settings/tests/interaction.rs`'s `PrivateBus` posture: a
//! private `dbus-daemon` this test owns outright, so the developer's real
//! session bus is never touched. It skips visibly (a greppable `LEXSKIP:`
//! marker) when no `dbus-daemon` is on `PATH` — **CI must provide
//! `dbus-daemon` for these gates to actually run.**
//!
//! The watcher is reached through the `spawn_watch_on_bus` seam added for this
//! test (analogous to the existing `spawn_worker_on_bus`): production always
//! passes `None` (the session bus); here we pass the private bus address.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_contract::{COMPOSITOR_BUS_NAME, COMPOSITOR_PATH};
use icedtea_settings::app::Msg;
use icedtea_settings::compositor_reload::{ReloadClient, ReloadOutcome};
use icedtea_settings::ipc::reload::{
    Answer, ReloadRequest, spawn_watch_on_bus, spawn_worker_on_bus,
};
use icedtea_ui::view::Inbox;

/// How long a freshly spawned `dbus-daemon` gets to print its address.
const BUS_BOOT: Duration = Duration::from_secs(5);
/// How long to keep re-emitting / polling before giving up on a signal that
/// should arrive (subscription setup is asynchronous, so early emits are lost
/// and must be retried until one lands).
const REACT: Duration = Duration::from_secs(10);

/// A private session-bus instance this test owns outright, killed on drop.
struct PrivateBus {
    address: String,
    child: Child,
}

impl PrivateBus {
    /// Spawn `dbus-daemon --session --nofork --print-address` and read its
    /// first line of stdout as the bus address. `None` if the binary is
    /// missing or never prints one within [`BUS_BOOT`].
    fn spawn() -> Option<PrivateBus> {
        Self::spawn_with(&[])
    }

    /// The same at this socket, where another one may have been.
    fn spawn_at(socket: &std::path::Path) -> Option<PrivateBus> {
        let _ = std::fs::remove_file(socket);
        // Not the address that it prints, which has its own id.
        let address = format!("unix:path={}", socket.display());
        let mut bus = Self::spawn_with(&[&format!("--address={address}")])?;
        bus.address = address;
        Some(bus)
    }

    fn spawn_with(args: &[&str]) -> Option<PrivateBus> {
        let mut child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address"])
            .args(args)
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

/// A connection to `address` that can emit signals with an arbitrary member
/// name on `org.icedtea.Compositor` at `COMPOSITOR_PATH`, as the compositor or as
/// someone else. The watcher never deserialises the body, so it is always the empty tuple.
struct Emitter {
    conn: zbus::blocking::Connection,
}

impl Emitter {
    fn open(address: &str) -> Emitter {
        let emitter = Emitter::someone_else(address);
        let name = emitter.conn.request_name(COMPOSITOR_BUS_NAME);
        name.expect("the name of the compositor");
        emitter
    }

    fn someone_else(address: &str) -> Emitter {
        let conn = zbus::blocking::connection::Builder::address(address)
            .expect("address is well formed")
            .build()
            .expect("connect to the private bus");
        Emitter { conn }
    }

    /// To each connection there is by itself, for which nobody has to subscribe.
    fn emit_to_each(&self, member: &str) {
        let bus = zbus::blocking::fdo::DBusProxy::new(&self.conn).expect("the bus");
        for name in bus.list_names().expect("the names") {
            if name.starts_with(':') {
                self.conn
                    .emit_signal(
                        Some(name.as_str()),
                        COMPOSITOR_PATH,
                        COMPOSITOR_BUS_NAME,
                        member,
                        &(),
                    )
                    .expect("emit the signal");
            }
        }
    }

    /// Emit one signal named `member` on the compositor interface/path.
    fn emit(&self, member: &str) {
        let dest: Option<&str> = None;
        self.conn
            .emit_signal(dest, COMPOSITOR_PATH, COMPOSITOR_BUS_NAME, member, &())
            .expect("emit the signal");
    }
}

/// Re-emit `member` until the inbox produces a message or [`REACT`] elapses.
/// Returns the first message, or `None` on timeout.
fn emit_until_received(emitter: &Emitter, member: &str, inbox: &Inbox<Msg>) -> Option<Msg> {
    let deadline = Instant::now() + REACT;
    while Instant::now() < deadline {
        emitter.emit(member);
        std::thread::sleep(Duration::from_millis(50));
        if let Some(msg) = inbox.try_recv() {
            return Some(msg);
        }
    }
    None
}

/// A `ConfigReloaded` signal on the compositor interface/path reaches the
/// inbox as `Msg::ConfigReloaded`.
///
/// Mutation check: change `CONFIG_RELOADED` in `reload.rs` to any other string;
/// the filter no longer matches and this times out. Restore.
#[test]
fn a_config_reloaded_signal_reaches_the_inbox() {
    let Some(bus) = PrivateBus::spawn() else {
        eprintln!("LEXSKIP: a_config_reloaded_signal_reaches_the_inbox skipped — no dbus-daemon");
        return;
    };
    let (inbox, tx) = Inbox::<Msg>::new().expect("inbox");
    let _watch = spawn_watch_on_bus(tx, Some(bus.address.clone()))
        .expect("the ConfigReloaded watcher thread starts");

    let emitter = Emitter::open(&bus.address);
    match emit_until_received(&emitter, "ConfigReloaded", &inbox) {
        Some(Msg::ConfigReloaded) => {}
        other => panic!("expected Msg::ConfigReloaded, got {other:?}"),
    }
}

/// A signal on the same interface/path but a **different member** is delivered
/// to the watcher's stream (the `MatchRule` matches on interface + path only)
/// yet is *not* forwarded — the `member.as_str() == "ConfigReloaded"` filter
/// drops it.
///
/// Mutation check: replace the member filter with an unconditional `true`; the
/// wrong-member signal then forwards and the "stays empty" assertion fails.
/// Restore.
#[test]
fn a_signal_with_a_different_member_is_not_forwarded() {
    let Some(bus) = PrivateBus::spawn() else {
        eprintln!(
            "LEXSKIP: a_signal_with_a_different_member_is_not_forwarded skipped — no dbus-daemon"
        );
        return;
    };
    let (inbox, tx) = Inbox::<Msg>::new().expect("inbox");
    let _watch = spawn_watch_on_bus(tx, Some(bus.address.clone()))
        .expect("the ConfigReloaded watcher thread starts");

    let emitter = Emitter::open(&bus.address);

    // First prove the subscription is live and drain the confirming message,
    // so the silence below is attributable to the filter, not a watcher that
    // never subscribed.
    assert!(
        matches!(
            emit_until_received(&emitter, "ConfigReloaded", &inbox),
            Some(Msg::ConfigReloaded)
        ),
        "the subscription never came up — cannot test the filter"
    );
    while inbox.try_recv().is_some() {}

    // Now the wrong member, five times, then exactly one correct "fence"
    // signal. The bus delivers signals in emission order on a single
    // connection, so the fence arrives at the watcher strictly after all five
    // wrong-member signals: when the fence lands, every wrong-member signal
    // ahead of it has already been processed. The fence is emitted exactly
    // once, so at most one legitimate `Msg::ConfigReloaded` can exist — any
    // *extra* message in the inbox is a wrongly-forwarded wrong-member signal.
    for _ in 0..5 {
        emitter.emit("SomethingElse");
    }
    emitter.emit("ConfigReloaded");

    let deadline = Instant::now() + REACT;
    let mut first = None;
    while Instant::now() < deadline {
        if let Some(msg) = inbox.try_recv() {
            first = Some(msg);
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        matches!(first, Some(Msg::ConfigReloaded)),
        "the fence signal never arrived: {first:?}"
    );
    // Give any wrongly-forwarded wrong-member signals (which would sit behind
    // the fence, having been emitted first) time to land, then assert none did.
    std::thread::sleep(Duration::from_millis(150));
    assert!(
        inbox.try_recv().is_none(),
        "a non-ConfigReloaded member must not be forwarded"
    );
}

/// Only the compositor says that it has reloaded, also the one after a crash.
// Mutation check: do not look at who sent it; go by who had the name at the start.
#[test]
fn a_config_reloaded_signal_of_someone_else_is_none() {
    let Some(bus) = PrivateBus::spawn() else {
        eprintln!("LEXSKIP: no dbus-daemon");
        return;
    };
    let (inbox, tx) = Inbox::<Msg>::new().expect("inbox");
    let _watch = spawn_watch_on_bus(tx, Some(bus.address.clone())).expect("a watcher");
    let someone_else = Emitter::someone_else(&bus.address);
    for _ in 0..2 {
        let compositor = Emitter::open(&bus.address);
        assert!(emit_until_received(&compositor, "ConfigReloaded", &inbox).is_some());
        std::thread::sleep(Duration::from_millis(200));
        while inbox.try_recv().is_some() {}
        someone_else.emit("ConfigReloaded");
        someone_else.emit_to_each("ConfigReloaded");
        std::thread::sleep(Duration::from_millis(300));
        assert!(inbox.try_recv().is_none(), "that was not the compositor");
    }
}

/// Tells of each `ReloadConfig`, and answers it when it is let.
struct SlowCompositor(
    crossbeam_channel::Sender<()>,
    crossbeam_channel::Receiver<()>,
);

#[zbus::interface(name = "org.icedtea.Compositor")]
impl SlowCompositor {
    fn reload_config(&self) {
        let _ = self.0.send(());
        let _ = self.1.recv();
    }
}

/// The window is closed while the compositor does not answer: what waits is saved before
/// it is asked again, which it is once.
// Mutation check: reload after each.
#[test]
fn what_waits_when_the_window_is_closed_is_saved_before_the_next_reload() {
    let Some(bus) = PrivateBus::spawn() else {
        eprintln!("LEXSKIP: no dbus-daemon");
        return;
    };
    let (called, is_called) = crossbeam_channel::unbounded();
    let (answer, may_answer) = crossbeam_channel::unbounded();
    let _compositor = zbus::blocking::connection::Builder::address(bus.address.as_str())
        .and_then(|it| it.serve_at(COMPOSITOR_PATH, SlowCompositor(called, may_answer)))
        .and_then(|it| it.name(COMPOSITOR_BUS_NAME))
        .and_then(|it| it.build())
        .expect("a compositor");
    let store = icedtea_registry::Store::in_memory(icedtea_registry_schema::schema());
    let store = std::sync::Mutex::new(store.expect("a store"));
    let registry = icedtea_registry::Registry::direct(std::sync::Arc::new(store));
    let (inbox, tx) = Inbox::<Msg>::new().expect("inbox");
    let (requests, received) = crossbeam_channel::unbounded();
    let worker = spawn_worker_on_bus(received, Some(bus.address.clone())).expect("a worker");
    let mut cfg = icedtea_registry_schema::default_config();
    let mut apply = |accent: &str| {
        let since = vec![cfg.clone()];
        cfg.appearance.palette.accent = accent.to_string();
        let cfg = std::sync::Arc::new(cfg.clone());
        let request = ReloadRequest::Apply {
            answer: Answer::new(Some(tx.clone()), cfg.clone()),
            cfg,
            since,
            registry: registry.clone(),
        };
        requests.send(request).expect("queue it");
    };
    apply("#000001");
    is_called.recv_timeout(REACT).expect("the first reload");
    apply("#000002");
    apply("#000003");
    requests.send(ReloadRequest::Shutdown).expect("queue it");
    answer.send(()).expect("answer");
    is_called.recv_timeout(REACT).expect("the last reload");
    let stored = icedtea_registry_schema::Config::load(&registry).expect("read back");
    assert_eq!(stored.appearance.palette.accent, "#000003");
    // Whatever else it asks for.
    drop(answer);
    worker.join().expect("it stops");
    assert!(is_called.is_empty(), "one reload for all that waited");
    for _ in 0..3 {
        let answer = inbox.try_recv();
        assert!(
            matches!(answer, Some(Msg::Applied { result: Ok(_), .. })),
            "{answer:?}"
        );
    }
}

/// The bus drops both connections. Reloads are heard of again, and the next Apply reaches the
/// compositor.
// Mutation checks: end the watcher with its connection; keep the connection for the reloads.
#[test]
fn both_connections_are_made_again_after_the_bus_dropped_them() {
    let dir = tempfile::tempdir().expect("a directory");
    let socket = dir.path().join("bus");
    let Some(bus) = PrivateBus::spawn_at(&socket) else {
        eprintln!("LEXSKIP: no dbus-daemon");
        return;
    };
    let (inbox, tx) = Inbox::<Msg>::new().expect("inbox");
    let _watch = spawn_watch_on_bus(tx, Some(bus.address.clone())).expect("a watcher");
    let mut client = ReloadClient::on_bus(Some(&bus.address));
    let compositor = |bus: &PrivateBus| {
        let (called, _) = crossbeam_channel::unbounded();
        let (_, may_answer) = crossbeam_channel::unbounded();
        let conn = zbus::blocking::connection::Builder::address(bus.address.as_str())
            .and_then(|it| it.serve_at(COMPOSITOR_PATH, SlowCompositor(called, may_answer)))
            .and_then(|it| it.name(COMPOSITOR_BUS_NAME))
            .and_then(|it| it.build())
            .expect("a compositor");
        Emitter { conn }
    };
    let first = compositor(&bus);
    assert!(emit_until_received(&first, "ConfigReloaded", &inbox).is_some());
    assert_eq!(client.reload(), ReloadOutcome::Reloaded);
    drop((first, bus));
    std::thread::sleep(Duration::from_millis(700));
    while inbox.try_recv().is_some() {}

    let bus = PrivateBus::spawn_at(&socket).expect("a bus");
    let second = compositor(&bus);
    assert_eq!(client.reload(), ReloadOutcome::Reloaded);
    assert!(emit_until_received(&second, "ConfigReloaded", &inbox).is_some());
}

/// Each try is over before the next, and leaves nothing behind.
// Mutation check: connect without a limit, or leave that to a thread.
#[test]
fn a_bus_that_says_nothing_is_let_go_of() {
    use std::io::Read as _;
    let dir = tempfile::tempdir().expect("a directory");
    let path = dir.path().join("bus");
    let bus = std::os::unix::net::UnixListener::bind(&path).expect("a socket");
    let (inbox, tx) = Inbox::new().expect("an inbox");
    let address = format!("unix:path={}", path.display());
    let _watcher = spawn_watch_on_bus(tx, Some(address));
    let (mut client, _) = bus.accept().expect("a client");
    let limit = Some(Duration::from_secs(30));
    client.set_read_timeout(limit).expect("a limit");
    let mut said = Vec::new();
    client.read_to_end(&mut said).expect("it hangs up");
    drop(inbox);
}

/// What each thread told as a warning or worse.
type Told = Arc<Mutex<Vec<(std::thread::ThreadId, Vec<u8>)>>>;

/// What is told from now on. There can be one in a process.
fn warnings() -> Told {
    struct Sink(Told);
    impl std::io::Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let told = (std::thread::current().id(), bytes.to_vec());
            self.0.lock().expect("not poisoned").push(told);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let log = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&log);
    tracing_subscriber::fmt()
        .with_max_level(tracing_subscriber::filter::LevelFilter::WARN)
        .with_writer(move || Sink(Arc::clone(&sink)))
        .init();
    log
}

/// Why there is no word of the compositor is told once for each time that the bus is away.
/// The watchers of other tests may tell it as well.
// Mutation checks: tell it at each try, or only the first time ever, or not at all.
#[test]
fn a_bus_that_is_away_is_told_of_once() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("bus");
    let log = warnings();
    let (inbox, tx) = Inbox::<Msg>::new().expect("inbox");
    let address = format!("unix:path={}", socket.display());
    let watch = spawn_watch_on_bus(tx, Some(address)).expect("a watcher");
    for outage in 1..=2 {
        // It tries again each second.
        std::thread::sleep(Duration::from_millis(2500));
        let mut log = log.lock().expect("not poisoned").clone();
        log.retain(|(thread, _)| *thread == watch.thread().id());
        let log: Vec<u8> = log.into_iter().flat_map(|(_, told)| told).collect();
        let log = String::from_utf8(log).expect("text");
        assert_eq!(log.matches("not told").count(), outage, "{log}");
        let Some(bus) = PrivateBus::spawn_at(&socket) else {
            eprintln!("LEXSKIP: no dbus-daemon");
            return;
        };
        let compositor = Emitter::open(&bus.address);
        assert!(emit_until_received(&compositor, "ConfigReloaded", &inbox).is_some());
        while inbox.try_recv().is_some() {}
    }
}
