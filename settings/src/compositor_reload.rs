//! Best-effort `org.icedtea.Compositor` reload client. After a config edit is
//! written to the redb store, the settings app asks the running compositor
//! to re-read it via `ReloadConfig`. If no compositor is running (bus or
//! service absent), that's fine -- the write already landed on disk and
//! will apply on the compositor's next start.

use std::time::Duration;

use icedtea_contract::{COMPOSITOR_BUS_NAME, COMPOSITOR_IFACE, COMPOSITOR_PATH};
use zbus::blocking::Connection;
use zbus::connection::Builder;

/// The deadline put on the `ReloadConfig` call itself, via
/// `method_timeout`, so a wedged compositor cannot block the worker thread
/// indefinitely either. Mirrors `ipc::portal::PORTAL_CALL_TIMEOUT`.
const RELOAD_CALL_TIMEOUT: Duration = Duration::from_secs(20);

/// The outcome of a [`ReloadClient::reload`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReloadOutcome {
    /// The compositor accepted `ReloadConfig`.
    Reloaded,
    /// No compositor is reachable on the session bus (or it rejected the
    /// call, or the connect/call deadline elapsed). The config write already
    /// happened; this is not an error.
    CompositorAbsent,
}

/// Issues `org.icedtea.Compositor`'s `ReloadConfig` from the GTK thread.
/// `call_method` awaits a reply, so both the connect and the call are given
/// a deadline rather than
/// left to block forever (mirrors `shell::compositor_client::CompositorProxy`).
pub struct ReloadClient {
    address: Option<String>,
    conn: Option<Connection>,
}

impl ReloadClient {
    /// Connect to the session bus if one is reachable. Never panics --
    /// absence of a bus (e.g. in a headless test) just leaves `conn: None`,
    /// so every subsequent `reload()` reports `CompositorAbsent`.
    pub fn new() -> Self {
        Self::on_bus(None)
    }

    /// [`ReloadClient::new`], against one named bus address.
    ///
    /// `None` is `$DBUS_SESSION_BUS_ADDRESS`, as before. A test passes an
    /// address instead: the environment is process-global, and a unit test
    /// that reached the *developer's* live bus would blocking-call
    /// `ReloadConfig` on whatever owns `org.icedtea.Compositor` there —
    /// forcing a real compositor to reload mid-`cargo test`. An address
    /// nothing is listening on fails at once, here and later, and every
    /// `reload()` reports `CompositorAbsent`.
    #[must_use]
    pub fn on_bus(address: Option<&str>) -> Self {
        ReloadClient {
            address: address.map(str::to_owned),
            conn: connect(address).ok(),
        }
    }

    /// Ask the running compositor to re-read config. Best-effort: if the bus
    /// or the WM service is absent, report `CompositorAbsent` (the redb write
    /// already happened; the change applies on next compositor start). A connection that the
    /// bus dropped is opened again.
    pub fn reload(&mut self) -> ReloadOutcome {
        if self.conn.as_ref().is_none_or(|conn| conn.is_closed()) {
            self.conn = connect(self.address.as_deref()).ok();
        }
        let Some(conn) = &self.conn else {
            return ReloadOutcome::CompositorAbsent;
        };
        // zbus's #[interface] exposes Rust methods in PascalCase, so the wire
        // member is ReloadConfig (matching FocusWindow/CloseWindow/SetWorkspace
        // in shell/src/compositor_client.rs).
        match conn.call_method(
            Some(COMPOSITOR_BUS_NAME),
            COMPOSITOR_PATH,
            Some(COMPOSITOR_IFACE),
            "ReloadConfig",
            &(),
        ) {
            Ok(_) => ReloadOutcome::Reloaded,
            Err(_) => ReloadOutcome::CompositorAbsent,
        }
    }
}

impl Default for ReloadClient {
    fn default() -> Self {
        Self::new()
    }
}

/// The bus at this address, or the session's.
pub(crate) fn bus_at(address: Option<&str>) -> zbus::Result<Builder<'_>> {
    match address {
        Some(address) => Builder::address(address),
        None => Builder::session(),
    }
}

/// With a limit for connecting as well as for each call.
fn connect(address: Option<&str>) -> zbus::Result<Connection> {
    icedtea_registry::bus::connect(bus_at(address)?, RELOAD_CALL_TIMEOUT)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `ReloadClient::new()` must never panic, bus or no bus -- the
    /// settings app has to be usable (and testable) without a running
    /// session bus.
    #[test]
    fn new_does_not_panic_without_a_bus() {
        let mut client = ReloadClient::new();
        // Whether or not this test environment happens to have a session
        // bus, calling reload() must not panic either.
        let _ = client.reload();
    }
}
