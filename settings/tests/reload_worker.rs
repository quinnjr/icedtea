//! The worker that saves what is applied, and has the compositor read it again.
//!
//! Each test has a `dbus-daemon` of its own, so that the session's is left alone. It is skipped
//! with a `LEXSKIP:` line where there is none.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use icedtea_contract::{COMPOSITOR_BUS_NAME, COMPOSITOR_PATH};
use icedtea_settings::app::Msg;
use icedtea_settings::compositor_reload::{ReloadClient, ReloadOutcome};
use icedtea_settings::ipc::reload::{Answer, ReloadRequest, spawn_worker_on_bus};
use icedtea_ui::view::Inbox;

/// How long a freshly spawned `dbus-daemon` gets to print its address.
const BUS_BOOT: Duration = Duration::from_secs(5);
/// How long the worker may take to ask for a reload.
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
    let _compositor = icedtea_bus::connect(
        zbus::connection::Builder::address(bus.address.as_str())
            .serve_at(COMPOSITOR_PATH, SlowCompositor(called, may_answer))
            .name(COMPOSITOR_BUS_NAME),
    )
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

/// The bus drops the connection. The next Apply reaches the compositor.
// Mutation check: keep the connection.
#[test]
fn the_connection_is_made_again_after_the_bus_dropped_it() {
    let dir = tempfile::tempdir().expect("a directory");
    let socket = dir.path().join("bus");
    let Some(bus) = PrivateBus::spawn_at(&socket) else {
        eprintln!("LEXSKIP: no dbus-daemon");
        return;
    };
    let mut client = ReloadClient::on_bus(Some(&bus.address));
    let compositor = |bus: &PrivateBus| {
        let (called, _) = crossbeam_channel::unbounded();
        let (_, may_answer) = crossbeam_channel::unbounded();
        icedtea_bus::connect(
            zbus::connection::Builder::address(bus.address.as_str())
                .serve_at(COMPOSITOR_PATH, SlowCompositor(called, may_answer))
                .name(COMPOSITOR_BUS_NAME),
        )
        .expect("a compositor")
    };
    let first = compositor(&bus);
    assert_eq!(client.reload(), ReloadOutcome::Reloaded);
    drop((first, bus));
    std::thread::sleep(Duration::from_millis(700));

    let bus = PrivateBus::spawn_at(&socket).expect("a bus");
    let _second = compositor(&bus);
    assert_eq!(client.reload(), ReloadOutcome::Reloaded);
}
