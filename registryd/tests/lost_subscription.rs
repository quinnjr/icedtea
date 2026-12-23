//! A bus that does not let us subscribe to what changes in the registry.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use icedtea_registry::{Registry, Store};
use icedtea_registry_schema::{power, schema};
use zbus::blocking::connection::Builder;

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
        Builder::address(address.as_str())?.build()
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

/// The bus may drop only the connection that tells of the changes. It is made again, even if
/// not at once, for as long as someone has the handle.
// Mutation checks: end with the connection; do not tell of the gap; give up at the first
// failure; do not look for the handle.
#[test]
fn a_watch_that_is_dropped_is_made_again() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    let address = bus.address.clone();
    let daemon = Builder::address(address.as_str())
        .and_then(|bus| bus.name(icedtea_registry::REGISTRY_BUS_NAME))
        .and_then(|bus| bus.build())
        .expect("the name");
    let (opened, connections) = mpsc::channel();
    let tries = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&tries);
    let registry = Registry::with_connections(move || {
        // The calls, the watch, and then the first try to have that again.
        if count.fetch_add(1, Ordering::SeqCst) == 2 {
            return Err(zbus::Error::Failure("no more connections".to_string()));
        }
        let conn = Builder::address(address.as_str())?.build()?;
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
    assert_eq!(tries.load(Ordering::SeqCst), 4);
    let sent = change(2);
    assert_eq!(next(), sent);

    drop(registry);
    let watch = connections.recv().expect("one for the watch");
    watch.close().expect("close");
    // It hangs up instead of calling.
    let more = hears.recv_timeout(Duration::from_secs(10));
    assert_eq!(more, Err(mpsc::RecvTimeoutError::Disconnected));
    assert_eq!(tries.load(Ordering::SeqCst), 4);
}
