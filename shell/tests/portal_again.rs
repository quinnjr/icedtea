//! The shell as the portal's backend for settings, on a bus that comes late and goes.

#[path = "support/portal.rs"]
mod portal;
#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::collections::HashMap;
use std::time::Duration;

use icedtea_bus::Proxy;
use icedtea_registry_schema::ColorScheme;
use icedtea_shell::apps::{Apps, NAME, PATH};
use icedtea_shell::style::Look;
use zbus::connection::Builder;
use zbus::{OwnedVariant, Variant};

/// The backend comes to each bus there is by itself, and says how it is: whoever was there before
/// has asked in vain.
// Mutation checks: try only when there is another look; do not watch for the end of the
// connection; tell only what has changed.
#[test]
fn the_backend_is_on_the_bus_whenever_there_is_one() {
    let dir = tempfile::tempdir().expect("a directory");
    let socket = dir.path().join("bus");
    let address = format!("unix:path={}", socket.display());
    private_bus::point_session_bus_at(&address);
    let apps = Apps::start();
    let look = Look {
        scheme: ColorScheme::Light,
        ..Look::default()
    };
    apps.tell(&look, &Default::default());
    // It has tried by now.
    std::thread::sleep(Duration::from_millis(300));
    for time in ["late", "again"] {
        // Not where the backend looks for it, which may be on it before anybody here listens.
        let begun = dir.path().join("begun");
        let Some(bus) = private_bus::spawn_at(&begun) else {
            eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
            return;
        };
        let client = icedtea_bus::connect(Builder::address(&*bus.address)).expect("the bus");
        let interface = "org.freedesktop.impl.portal.Settings";
        let portal = Proxy::new(&client, NAME, PATH, interface).expect("a proxy");
        let told = portal::Told::by(&client, NAME, interface);
        std::fs::rename(&begun, &socket).expect("the bus is there");
        let mut all = HashMap::new();
        while all.len() < 2 {
            let (_, key, value) = told.next();
            all.insert(key, value);
        }
        assert_eq!(*all["color-scheme"], Variant::from(2_u32), "{time}");
        let read: OwnedVariant = portal
            .call("Read", &("org.freedesktop.appearance", "color-scheme"))
            .expect("an answer");
        assert_eq!(read, all["color-scheme"], "{time}");
    }
}
