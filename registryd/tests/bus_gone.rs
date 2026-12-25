//! Losing the bus ends the daemon as a failure, and its unit starts it again. However it ends,
//! the next start finds a file that was closed, and has nothing to repair.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use icedtea_registry::REGISTRY_BUS_NAME;
use rustix::process::{Pid, Signal, kill_process};

#[path = "../../session/tests/support/mod.rs"]
mod support;
#[path = "../../session/tests/support/without_bus.rs"]
mod without_bus;

fn daemon(db: &Path) -> Command {
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_icedtea-registryd"));
    daemon.arg("--db").arg(db);
    daemon
}

fn needs_repair(db: &Path) -> bool {
    let is_repaired = Arc::new(AtomicBool::new(false));
    let repairs = Arc::clone(&is_repaired);
    let db = redb::Database::builder()
        .set_repair_callback(move |_| repairs.store(true, Ordering::SeqCst))
        .open(db);
    db.expect("the file");
    is_repaired.load(Ordering::SeqCst)
}

// Mutation checks: go on without it, or end as if all were well; leave the file open.
#[test]
fn a_daemon_that_the_bus_dropped_ends_as_a_failure() {
    let dir = tempfile::tempdir().expect("a directory");
    let db = dir.path().join("registry.redb");
    without_bus::ends_as_a_failure_without_its_bus(&mut daemon(&db), REGISTRY_BUS_NAME);
    assert!(!db.exists() || !needs_repair(&db));
}

// Mutation checks: do not listen to the signal; leave the file open.
#[test]
fn a_daemon_that_is_told_to_stop_closes_the_file() {
    for (signal, is_open, code) in [
        (Signal::TERM, false, Some(0)),
        (Signal::INT, false, Some(0)),
        // The control.
        (Signal::KILL, true, None),
    ] {
        let dir = tempfile::tempdir().expect("a directory");
        let db = dir.path().join("registry.redb");
        let ended = without_bus::ended_by(&mut daemon(&db), REGISTRY_BUS_NAME, |daemon, bus| {
            kill_process(Pid::from_child(daemon), signal).expect("it is there");
            bus
        });
        let Some(ended) = ended else {
            return;
        };
        assert_eq!(ended.code(), code, "{signal:?}");
        assert_eq!(needs_repair(&db), is_open, "{signal:?}");
    }
}
