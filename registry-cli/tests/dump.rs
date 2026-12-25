//! What the CLI does with values that cannot be read.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use icedtea_registry::{Store, Value, service};

/// A backup that is not complete says so, and has the rest.
// Mutation checks: end with success; do not name what is left out; print nothing then.
#[test]
fn a_dump_names_what_it_leaves_out_and_fails() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    private_bus::point_session_bus_at(&bus.address);
    let store = Store::in_memory(icedtea_registry_schema::schema()).expect("a store");
    store.set("/mine/good", &Value::Uint(7)).expect("set");
    let store = Arc::new(Mutex::new(store));
    let (changes, changed) = crossbeam_channel::unbounded();
    let _daemon = service::spawn(Arc::clone(&store), changed, changes).expect("a daemon");
    let dump = || -> Output {
        let mut cli = Command::new(env!("CARGO_BIN_EXE_registry"));
        cli.args(["dump", "/mine"]).output().expect("run it")
    };
    let rows = |output: &Output| -> serde_json::Value {
        serde_json::from_slice(&output.stdout).expect("JSON")
    };

    let whole = dump();
    assert!(
        whole.status.success() && whole.stderr.is_empty(),
        "{whole:?}"
    );
    let good = rows(&whole);
    assert!(good.get("/mine/good").is_some(), "{good}");

    let damage = store
        .lock()
        .expect("the store")
        .set_raw("/mine/deep/bad", &[250]);
    damage.expect("damage");
    let partial = dump();
    assert_eq!(partial.status.code(), Some(1), "{partial:?}");
    assert_eq!(rows(&partial), good);
    let said = String::from_utf8_lossy(&partial.stderr);
    assert!(said.contains("left out /mine/deep/bad"), "{said}");
    assert!(!said.contains("/mine/good"), "{said}");
    // The storage itself is fine.
    let last = said.lines().last();
    let summary = "registry: the dump is without 1 of the values, which cannot be read";
    assert_eq!(last, Some(summary));
}
