//! The shell as the portal's backend for settings, on a bus that comes late and goes.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::collections::HashMap;
use std::sync::mpsc;
use std::time::Duration;

use icedtea_registry_schema::ColorScheme;
use icedtea_shell::apps::{Apps, NAME, PATH};
use icedtea_shell::style::Look;
use zbus::blocking::{Proxy, connection::Builder};
use zbus::zvariant::{OwnedValue, Value};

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
    apps.tell(&Look {
        scheme: ColorScheme::Light,
        ..Look::default()
    });
    // It has tried by now.
    std::thread::sleep(Duration::from_millis(300));
    for time in ["late", "again"] {
        let Some(bus) = private_bus::spawn_at(&socket) else {
            eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
            return;
        };
        let client = Builder::address(&*bus.address).expect("an address");
        let client = client.build().expect("the bus");
        let interface = "org.freedesktop.impl.portal.Settings";
        let portal = Proxy::new(&client, NAME, PATH, interface).expect("a proxy");
        let signals = portal.receive_signal("SettingChanged").expect("a match");
        let (tx, told) = mpsc::channel();
        std::thread::spawn(move || signals.for_each(|signal| drop(tx.send(signal))));
        let mut all = HashMap::new();
        while all.len() < 2 {
            let signal = told.recv_timeout(Duration::from_secs(20)).expect(time);
            let body = signal.body();
            let (_, key, value): (String, String, Value<'_>) =
                body.deserialize().expect("three things");
            all.insert(key, value.try_to_owned().expect("no descriptor"));
        }
        assert_eq!(*all["color-scheme"], Value::from(2_u32), "{time}");
        let read: OwnedValue = portal
            .call("Read", &("org.freedesktop.appearance", "color-scheme"))
            .expect("an answer");
        assert_eq!(read, all["color-scheme"], "{time}");
    }
}
