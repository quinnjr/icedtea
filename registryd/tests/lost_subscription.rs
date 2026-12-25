//! A bus that does not let us subscribe to what changes in the registry.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use icedtea_registry::{Registry, Store};
use icedtea_registry_schema::{power, schema};

/// Changes are heard of again once that is possible, and not to be able to is told.
// Mutation check: have `watch` return without having subscribed.
#[test]
fn a_subscription_that_fails_is_tried_again() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    let address = bus.address.clone();
    let is_gone = AtomicBool::new(false);
    let registry = Registry::with_connections(move || {
        if is_gone.swap(true, Ordering::SeqCst) {
            return Err(zbus::Error::Failure("no more connections".to_string()));
        }
        icedtea_bus::connect(zbus::connection::Builder::address(address.as_str()))
    })
    .expect("a registry");
    let connect = || {
        let store = Store::in_memory(schema())?;
        Ok(Registry::direct(Arc::new(Mutex::new(store))))
    };
    let (told, hears) = mpsc::channel();
    power::follow(Some(registry), connect, move |policy| {
        let _ = told.send(policy.is_ok());
    })
    .expect("a thread");
    let next = || hears.recv_timeout(Duration::from_secs(10));
    assert_eq!((next(), next()), (Ok(false), Ok(true)));
}

/// What was told as a warning or worse from now on. There can be one in a process.
fn warnings() -> Arc<Mutex<Vec<u8>>> {
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("not poisoned").extend(bytes);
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

/// The bus may drop only the connection that tells of the changes. It is made again, even if
/// not at once, for as long as someone has the handle.
// Mutation checks: end with the connection; do not tell of the gap; give up at the first
// failure; do not look for the handle; tell why each time, or never.
#[test]
fn a_watch_that_is_dropped_is_made_again() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    let address = bus.address.clone();
    let daemon = icedtea_bus::connect(
        zbus::connection::Builder::address(address.as_str())
            .name(icedtea_registry::REGISTRY_BUS_NAME),
    )
    .expect("the name");
    let log = warnings();
    let (opened, connections) = mpsc::channel();
    let tries = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&tries);
    let registry = Registry::with_connections(move || {
        // The calls, the watch, and then the first tries to have that again.
        if [2, 3].contains(&count.fetch_add(1, Ordering::SeqCst)) {
            return Err(zbus::Error::Failure("no more connections".to_string()));
        }
        let conn = icedtea_bus::connect(zbus::connection::Builder::address(address.as_str()))?;
        let _ = opened.send(conn.clone());
        Ok(conn)
    })
    .expect("a registry");
    let (told, hears) = mpsc::channel();
    registry
        .watch("/a".to_string(), move |changes, seq| {
            let _ = told.send((changes.to_vec(), seq));
        })
        .expect("a watch");
    let change = |seq: u64| {
        let changes = vec![("/a/b".to_string(), true)];
        let (path, iface) = (
            icedtea_registry::REGISTRY_PATH,
            icedtea_registry::REGISTRY_IFACE,
        );
        daemon
            .emit_signal(
                None::<&str>,
                path,
                iface,
                "Changed",
                &(changes.clone(), seq),
            )
            .expect("send");
        (changes, seq)
    };
    let next = || hears.recv_timeout(Duration::from_secs(10)).expect("a call");
    let sent = change(1);
    assert_eq!(next(), sent);

    let _calls = connections.recv().expect("one for the calls");
    let watch = connections.recv().expect("one for the watch");
    watch.close().expect("close");
    assert_eq!(next(), (Vec::new(), 0));
    assert_eq!(tries.load(Ordering::SeqCst), 5);
    let sent = change(2);
    assert_eq!(next(), sent);
    let log = String::from_utf8(log.lock().expect("not poisoned").clone()).expect("text");
    assert_eq!(log.matches("no more connections").count(), 1, "{log}");

    drop(registry);
    let watch = connections.recv().expect("one for the watch");
    watch.close().expect("close");
    // It hangs up instead of calling.
    let more = hears.recv_timeout(Duration::from_secs(10));
    assert_eq!(more, Err(mpsc::RecvTimeoutError::Disconnected));
    assert_eq!(tries.load(Ordering::SeqCst), 5);
}

/// Counts what it is asked.
struct Counts(u64);

#[zbus::interface(name = "org.icedtea.Registry")]
impl Counts {
    fn seq(&mut self) -> u64 {
        self.0 += 1;
        self.0
    }
}

/// The bus may drop the connection for the calls as well. All who have the handle get another,
/// also if there is none to be had at once.
// Mutation checks: keep the one that is closed; keep the new one to the handle that asked.
#[test]
fn a_connection_for_calls_that_is_dropped_is_made_again() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    let address = bus.address.clone();
    let _daemon = icedtea_bus::connect(
        zbus::connection::Builder::address(address.as_str())
            .serve_at(icedtea_registry::REGISTRY_PATH, Counts(0))
            .name(icedtea_registry::REGISTRY_BUS_NAME),
    )
    .expect("a daemon");
    let (opened, connections) = mpsc::channel();
    let tries = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&tries);
    let registry = Registry::with_connections(move || {
        if count.fetch_add(1, Ordering::SeqCst) == 1 {
            return Err(zbus::Error::Failure("no more connections".to_string()));
        }
        let conn = icedtea_bus::connect(zbus::connection::Builder::address(address.as_str()))?;
        let _ = opened.send(conn.clone());
        Ok(conn)
    })
    .expect("a registry");
    let other = registry.clone();
    assert_eq!(registry.seq(), Ok(1));
    let first = connections.recv().expect("one for the calls");
    first.close().expect("close");
    registry.seq().expect_err("there is none to be had");
    assert_eq!((registry.seq(), other.seq()), (Ok(2), Ok(3)));
    assert_eq!(tries.load(Ordering::SeqCst), 3);
}
