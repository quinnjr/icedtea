//! A registry daemon that takes too long, which only one on a bus can.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::time::Duration;

use icedtea_registry::{REGISTRY_BUS_NAME, REGISTRY_PATH, Registry};
use zbus::blocking::connection::Builder;

/// It is there, and gives no value.
struct Slow;

#[zbus::interface(name = "org.icedtea.Registry")]
impl Slow {
    async fn get(&self, _path: &str) -> (u8, Vec<u8>, bool) {
        std::future::pending().await
    }

    fn seq(&self) -> u64 {
        1
    }
}

/// A default taken for a value that is late could be saved over it.
// Mutation check: have `fixed` treat no answer like a key that is damaged.
#[test]
fn a_value_that_is_late_is_not_taken_for_its_default() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    let connect = || Builder::address(bus.address.as_str()).expect("an address");
    let _slow = connect()
        .serve_at(REGISTRY_PATH, Slow)
        .and_then(|builder| builder.name(REGISTRY_BUS_NAME))
        .and_then(|builder| builder.build())
        .expect("a registry");
    let conn = connect().method_timeout(Duration::from_millis(200)).build();
    let registry = Registry::with_connection(conn.expect("a client")).expect("a registry");
    icedtea_registry_schema::Behavior::load(&registry).expect_err("it did not say");
}
