//! A registry daemon that hangs, and is started again: whoever starts meanwhile does not wait
//! for it, and has the settings when they come.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_registry::{REGISTRY_BUS_NAME, REGISTRY_PATH, Registry, RegistryError, Store, service};
use icedtea_registry_schema::loading::{in_background, until_it_works};
use icedtea_registry_schema::{Config, connect, default_config, schema};
use zbus::blocking::connection::Builder;

struct Silent;

#[zbus::interface(name = "org.icedtea.Registry")]
impl Silent {
    async fn list(&self, _prefix: &str, _recurse: bool) -> Vec<(String, u8)> {
        std::future::pending().await
    }

    async fn get(&self, _path: &str) -> (u8, Vec<u8>, bool) {
        std::future::pending().await
    }
}

// Mutation check: read once only; ask the daemon something in `connect`.
#[test]
fn settings_come_from_the_daemon_that_follows_one_that_hangs() -> Result<(), RegistryError> {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return Ok(());
    };
    private_bus::point_session_bus_at(&bus.address);
    let silent = Builder::address(bus.address.as_str())
        .and_then(|builder| builder.serve_at(REGISTRY_PATH, Silent))
        .and_then(|builder| builder.name(REGISTRY_BUS_NAME))
        .and_then(|builder| builder.build())
        .expect("a registry");

    let start = Instant::now();
    let registry = connect()?;
    let loading = in_background(move || until_it_works(|| Config::load(&registry)));
    assert!(loading.recv_timeout(Duration::from_millis(500)).is_err());
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "it was waited for"
    );

    let mut saved = default_config();
    saved.workspace_names = vec!["mine".to_string()];
    let store = Arc::new(Mutex::new(Store::in_memory(schema())?));
    saved
        .save(&Registry::direct(Arc::clone(&store)))
        .expect("save");
    silent.close().expect("it ends");
    let (tx, rx) = crossbeam_channel::unbounded();
    let _daemon = service::spawn(store, rx, tx).expect("a registry");
    let late = loading.recv_timeout(Duration::from_secs(30));
    assert_eq!(late.expect("it comes").workspace_names, ["mine"]);
    Ok(())
}
