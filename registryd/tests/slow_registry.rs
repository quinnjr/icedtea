//! A registry daemon that takes long, and has a value that we do not know.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::time::Duration;

use icedtea_registry::{REGISTRY_BUS_NAME, REGISTRY_PATH, Registry, RegistryError, bus};
use zbus::blocking::connection::Builder;

struct Slow;

#[zbus::interface(name = "org.icedtea.Registry")]
impl Slow {
    fn seq(&self) -> u64 {
        std::thread::sleep(bus::PATIENCE + Duration::from_secs(1));
        7
    }

    fn get(&self, _path: &str) -> (u8, Vec<u8>, bool) {
        (250, vec![250, 1], false)
    }
}

/// Settings that are late are still the user's: only who must not wait gives up on them.
// Mutation check: have either of the two connect as the other does.
#[test]
fn only_who_must_not_wait_gives_up_on_a_slow_registry() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    private_bus::point_session_bus_at(&bus.address);
    let _slow = Builder::address(bus.address.as_str())
        .and_then(|builder| builder.serve_at(REGISTRY_PATH, Slow))
        .and_then(|builder| builder.name(REGISTRY_BUS_NAME))
        .and_then(|builder| builder.build())
        .expect("a registry");
    let patient = Registry::connect().expect("a registry");
    let hasty = Registry::connect_in_time().expect("a registry");
    // It is there, and not the registry that is away.
    let newer = patient.get("/a");
    assert!(
        matches!(newer, Err(RegistryError::Corrupt { .. })),
        "{newer:?}"
    );
    let hasty = std::thread::spawn(move || hasty.seq());
    assert_eq!(patient.seq(), Ok(7));
    let late = hasty.join().expect("an answer");
    assert!(
        matches!(late, Err(RegistryError::Unavailable(_))),
        "{late:?}"
    );
}
