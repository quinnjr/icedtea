//! A bus that does not let us subscribe to what changes in the registry.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::sync::atomic::{AtomicBool, Ordering};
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
