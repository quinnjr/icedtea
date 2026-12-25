//! The window hears of settings that something else changes.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_registry::{Registry, Store, Value, service};
use icedtea_settings::app::Msg;
use icedtea_settings::ipc::watch_registry;
use icedtea_ui::view::Inbox;

// Mutation checks: do not watch; do not say that there may have been changes before.
#[test]
fn a_change_from_elsewhere_is_heard_of() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    private_bus::point_session_bus_at(&bus.address);
    let store = Store::in_memory(icedtea_registry_schema::schema()).expect("a store");
    let (changes, changed) = crossbeam_channel::unbounded();
    let store = Arc::new(Mutex::new(store));
    let _daemon = service::spawn(store, changed, changes).expect("a daemon");
    let (inbox, tx) = Inbox::new().expect("an inbox");
    // As the window does, which also reads and writes with it.
    let registry = Registry::connect().expect("the registry");
    watch_registry(registry.clone(), tx);
    let is_told = || {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(20) {
            match inbox.try_recv() {
                Some(Msg::SettingsChanged) => return true,
                Some(other) => panic!("{other:?}"),
                None => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        false
    };
    assert!(is_told(), "of what may have changed before");
    let other = Registry::connect().expect("the registry");
    let height = icedtea_registry_schema::Config::load(&other).expect("load");
    let height = Value::Uint(u64::from(height.appearance.bar_height.unsigned_abs()) + 1);
    let path = icedtea_registry_schema::appearance::BAR_HEIGHT;
    other.set(path, &height).expect("set");
    assert!(is_told(), "of a change");
    drop(registry);
}
