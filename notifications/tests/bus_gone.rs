//! Losing the bus ends the daemon as a failure, and its unit starts it again.

use std::process::Command;

use icedtea_contract::NOTIF_BUS_NAME;

#[path = "../../session/tests/support/mod.rs"]
mod support;
#[path = "../../session/tests/support/without_bus.rs"]
mod without_bus;

// Mutation check: go on without it, or end as if all were well.
#[test]
fn a_daemon_that_the_bus_dropped_ends_as_a_failure() {
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_icedtea-notifications"));
    without_bus::ends_as_a_failure_without_its_bus(&mut daemon, NOTIF_BUS_NAME);
}
