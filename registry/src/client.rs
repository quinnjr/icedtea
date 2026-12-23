//! The client side of the registry.
//!
//! A [`Registry`] is either a **daemon** connection (the production path: the
//! daemon is the sole opener of the file) or a **direct** handle onto an
//! in-process [`Store`] (for tests and for the daemon's own import path, where
//! no bus is involved). Both expose the same method surface, so a consumer is
//! written once and tested without a bus.
//!
//! Values are decoded to [`Value`]s; typed accessors live in the schema crate.
//! [`Registry::watch`] subscribes to the daemon's broadcast `Changed` signal and
//! filters by path prefix client-side; a direct handle cannot observe changes
//! from other processes and so never fires.

use std::sync::{Arc, Mutex};

use zbus::MatchRule;
use zbus::blocking::{Connection, Proxy};
use zbus::message::Type;

use crate::bus;
use crate::error::RegistryError;
use crate::signals::Signals;
use crate::store::{Batch, Store};
use crate::value::{Tag, Value};
use crate::{REGISTRY_BUS_NAME, REGISTRY_IFACE, REGISTRY_PATH};

/// Opens the bus. What comes in unasked has a connection of its own.
type Connect = Arc<dyn Fn() -> zbus::Result<Connection> + Send + Sync>;
/// Whether a direct handle's call fails, given its name and path.
type Fault = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

#[derive(Clone)]
enum Backend {
    Daemon {
        /// Opened again by [`Registry::proxy`] if the bus dropped it.
        proxy: Arc<Mutex<Proxy<'static>>>,
        connect: Connect,
    },
    Direct(Arc<Mutex<Store>>, Option<Fault>),
}

/// A registry handle: daemon-backed in production, direct-backed in tests.
#[derive(Clone)]
pub struct Registry {
    backend: Backend,
}

impl Registry {
    /// Connect to the session bus and bind the registry interface.
    pub fn connect() -> Result<Registry, RegistryError> {
        Self::with_connections(Connection::session)
    }

    /// [`Registry::connect`], for who must not wait for ever: not to have an answer in
    /// [`bus::PATIENCE`] is an error, though what was to be written may be all the same.
    pub fn connect_in_time() -> Result<Registry, RegistryError> {
        Self::with_connections(|| {
            let builder = zbus::connection::Builder::session()?;
            bus::connect(builder, bus::PATIENCE)
        })
    }

    /// Bind the registry interface on the bus that `connect` opens, for this and for each
    /// [`Registry::watch`], and again for a call after the bus dropped that for the calls.
    pub fn with_connections(
        connect: impl Fn() -> zbus::Result<Connection> + Send + Sync + 'static,
    ) -> Result<Registry, RegistryError> {
        let proxy = bind(&connect).map_err(unavailable)?;
        Ok(Registry {
            backend: Backend::Daemon {
                proxy: Arc::new(Mutex::new(proxy)),
                connect: Arc::new(connect),
            },
        })
    }

    /// A handle onto an in-process store. Not for production consumers — the
    /// daemon must be the only opener of the real file — but this is what keeps
    /// consumer unit tests hermetic.
    pub fn direct(store: Arc<Mutex<Store>>) -> Registry {
        Registry {
            backend: Backend::Direct(store, None),
        }
    }

    /// As [`Registry::direct`], but a call fails, as one does while the daemon
    /// cannot be reached, whenever `fails` says so. It is given what is called
    /// (`"get"`, `"set_many"`) and the path, which is empty where there are
    /// several or none.
    pub fn direct_failing(
        store: Arc<Mutex<Store>>,
        fails: impl Fn(&str, &str) -> bool + Send + Sync + 'static,
    ) -> Registry {
        Registry {
            backend: Backend::Direct(store, Some(Arc::new(fails))),
        }
    }

    /// The store of a direct handle, for the call `call` on `path`.
    fn store(
        &self,
        call: &str,
        path: &str,
    ) -> Result<Option<std::sync::MutexGuard<'_, Store>>, RegistryError> {
        match &self.backend {
            Backend::Direct(_, Some(fails)) if fails(call, path) => Err(
                RegistryError::Unavailable(format!("{call} {path} is to fail")),
            ),
            Backend::Direct(store, _) => Ok(Some(store.lock().unwrap_or_else(|e| e.into_inner()))),
            Backend::Daemon { .. } => Ok(None),
        }
    }

    pub fn get(&self, path: &str) -> Result<(Value, bool), RegistryError> {
        if let Some(store) = self.store("get", path)? {
            return store.get_effective(path);
        }
        let (tag, bytes, is_default): (u8, Vec<u8>, bool) =
            self.proxy()?.call("Get", &(path,)).map_err(unavailable)?;
        Ok((decode_wire(path, tag, &bytes)?, is_default))
    }

    pub fn get_stored(&self, path: &str) -> Result<Option<Value>, RegistryError> {
        if let Some(store) = self.store("get_stored", path)? {
            return store.get(path);
        }
        let (present, tag, bytes): (bool, u8, Vec<u8>) = self
            .proxy()?
            .call("GetStored", &(path,))
            .map_err(unavailable)?;
        if present {
            decode_wire(path, tag, &bytes).map(Some)
        } else {
            Ok(None)
        }
    }

    pub fn set(&self, path: &str, value: &Value) -> Result<u64, RegistryError> {
        if let Some(store) = self.store("set", path)? {
            return store.set(path, value).map(|c| c.seq);
        }
        self.get_stored(path)?;
        let (tag, bytes) = encode_wire(value);
        self.proxy()?
            .call("Set", &(path, tag, bytes))
            .map_err(unavailable)
    }

    pub fn unset(&self, path: &str) -> Result<u64, RegistryError> {
        if let Some(store) = self.store("unset", path)? {
            return store.unset(path).map(|c| c.seq);
        }
        self.proxy()?.call("Unset", &(path,)).map_err(unavailable)
    }

    pub fn reset(&self, prefix: &str) -> Result<u64, RegistryError> {
        if let Some(store) = self.store("reset", prefix)? {
            return store.reset(prefix).map(|(c, _)| c.seq);
        }
        self.proxy()?.call("Reset", &(prefix,)).map_err(unavailable)
    }

    pub fn set_many(&self, changes: &[(String, Value)]) -> Result<u64, RegistryError> {
        if let Some(store) = self.store("set_many", "")? {
            return store.set_many(changes).map(|c| c.seq);
        }
        for (path, _) in changes {
            self.get_stored(path)?;
        }
        self.proxy()?
            .call("SetMany", &(encode_changes(changes),))
            .map_err(unavailable)
    }

    /// Set `changes` and remove everything else under `roots`, as one commit
    /// (see [`Store::replace`]).
    pub fn replace(
        &self,
        roots: &[String],
        changes: &[(String, Value)],
    ) -> Result<u64, RegistryError> {
        if let Some(store) = self.store("replace", "")? {
            return store.replace(roots, changes).map(|(c, _)| c.seq);
        }
        self.commit(&Batch {
            roots: roots.to_vec(),
            set: changes.to_vec(),
            ..Batch::default()
        })
    }

    /// Do all of `batch`, or nothing (see [`Store::commit`]).
    pub fn commit(&self, batch: &Batch) -> Result<u64, RegistryError> {
        if let Some(store) = self.store("commit", "")? {
            return store.commit(batch).map(|(c, _)| c.seq);
        }
        let Batch {
            roots,
            set,
            unset,
            since,
        } = self.without_unreadable(batch)?;
        let since = (since.is_some(), since.unwrap_or_default());
        self.proxy()?
            .call("Commit", &(roots, encode_changes(&set), unset, since))
            .map_err(unavailable)
    }

    /// What is left to do of `batch`, as [`Store::commit`] neither replaces nor removes a
    /// value that cannot be read. A newer daemon can read some that we cannot, and would. One
    /// that comes between this look and the commit is lost.
    fn without_unreadable(&self, batch: &Batch) -> Result<Batch, RegistryError> {
        for (path, _) in &batch.set {
            self.get_stored(path)?;
        }
        let mut left = Batch {
            set: batch.set.clone(),
            since: batch.since,
            ..Batch::default()
        };
        for path in &batch.unset {
            match self.get_stored(path) {
                Err(RegistryError::Corrupt { .. }) => {}
                stored => {
                    stored?;
                    left.unset.push(path.clone());
                }
            }
        }
        for root in &batch.roots {
            let rows = self.dump_wire(root)?;
            let count = rows.len();
            let readable = rows.into_iter().filter_map(|(path, value)| {
                let is_readable = value.is_ok();
                is_readable.then_some(path)
            });
            let readable: Vec<String> = readable.collect();
            if readable.len() == count {
                left.roots.push(root.clone());
            } else {
                left.unset.extend(readable);
            }
        }
        Ok(left)
    }

    pub fn unset_many(&self, paths: &[String]) -> Result<u64, RegistryError> {
        if let Some(store) = self.store("unset_many", "")? {
            return store.unset_many(paths).map(|c| c.seq);
        }
        self.proxy()?
            .call("UnsetMany", &(paths,))
            .map_err(unavailable)
    }

    pub fn list(&self, prefix: &str, recurse: bool) -> Result<Vec<(String, Tag)>, RegistryError> {
        if let Some(store) = self.store("list", prefix)? {
            return store.list(prefix, recurse);
        }
        let rows: Vec<(String, u8)> = self
            .proxy()?
            .call("List", &(prefix, recurse))
            .map_err(unavailable)?;
        // As the store lists what it cannot read.
        let known = |(path, tag)| (path, Tag::from_u8(tag).unwrap_or(Tag::Null));
        Ok(rows.into_iter().map(known).collect())
    }

    /// All under `prefix` that can be read.
    pub fn dump(&self, prefix: &str) -> Result<Vec<(String, Value)>, RegistryError> {
        if let Some(store) = self.store("dump", prefix)? {
            return store.dump(prefix);
        }
        let rows = self.dump_wire(prefix)?.into_iter();
        let readable = rows.filter_map(|(path, value)| {
            let value = value
                .inspect_err(|err| tracing::warn!(%err, "skipping an unreadable registry row"));
            Some((path, value.ok()?))
        });
        Ok(readable.collect())
    }

    /// What the daemon has under `prefix`, whether we can read it or not.
    #[allow(clippy::type_complexity)]
    fn dump_wire(
        &self,
        prefix: &str,
    ) -> Result<Vec<(String, Result<Value, RegistryError>)>, RegistryError> {
        let rows: Vec<(String, u8, Vec<u8>)> = self
            .proxy()?
            .call("Dump", &(prefix,))
            .map_err(unavailable)?;
        let decode = |(path, tag, bytes): (String, u8, Vec<u8>)| {
            let value = decode_wire(&path, tag, &bytes);
            (path, value)
        };
        Ok(rows.into_iter().map(decode).collect())
    }

    /// A registered key's spec as JSON, or `None` for an unregistered path.
    pub fn spec_json(&self, path: &str) -> Result<Option<String>, RegistryError> {
        if let Some(store) = self.store("spec_json", path)? {
            let Some(spec) = store.schema().get(path) else {
                return Ok(None);
            };
            return serde_json::to_string(spec)
                .map(Some)
                .map_err(|e| RegistryError::Storage(format!("spec encode failed: {e}")));
        }
        let result: Result<String, zbus::Error> = self.proxy()?.call("Spec", &(path,));
        match result {
            Ok(json) => Ok(Some(json)),
            Err(zbus::Error::MethodError(name, _, _))
                if name.as_str() == "org.freedesktop.DBus.Error.Failed" =>
            {
                Ok(None)
            }
            Err(err) => Err(unavailable(err)),
        }
    }

    /// The current commit sequence (0 = nothing written yet).
    pub fn seq(&self) -> Result<u64, RegistryError> {
        if let Some(store) = self.store("seq", "")? {
            return store.seq();
        }
        self.proxy()?.call("Seq", &()).map_err(unavailable)
    }

    /// Subscribe to `Changed` and invoke `on_change` for each broadcast whose
    /// changed-path set intersects `prefix`, on a thread of its own. A direct handle
    /// cannot see other processes' changes, so it returns without ever firing.
    ///
    /// If the bus drops it, it subscribes again and then calls `on_change` once without a
    /// path and with 0, as there may be changes that it did not hear of. It never does once
    /// this handle and its clones are gone.
    ///
    /// # Errors
    ///
    /// When it cannot be subscribed to.
    pub fn watch<F>(&self, prefix: String, mut on_change: F) -> Result<(), RegistryError>
    where
        F: FnMut(&[(String, bool)], u64) + Send + 'static,
    {
        let Backend::Daemon { connect, .. } = &self.backend else {
            return Ok(());
        };
        let mut signals = subscribe(connect).map_err(unavailable)?;
        let connect = Arc::downgrade(connect);
        std::thread::spawn(move || {
            loop {
                while let Some(signal) = zbus::block_on(signals.next()) {
                    if connect.strong_count() == 0 {
                        return;
                    }
                    let changed = signal.and_then(|signal| {
                        signal.body().deserialize::<(Vec<(String, bool)>, u64)>()
                    });
                    let Ok((changes, seq)) = changed else {
                        continue;
                    };
                    let relevant = changes
                        .iter()
                        .any(|(path, _)| crate::path::is_path_prefix(&prefix, path));
                    if relevant {
                        on_change(&changes, seq);
                    }
                }
                let mut failures = 0;
                signals = loop {
                    let wait = bus::backoff(failures);
                    tracing::warn!(
                        ?wait,
                        "not told of changes in the registry; subscribing again"
                    );
                    std::thread::sleep(wait);
                    let Some(connect) = connect.upgrade() else {
                        return;
                    };
                    match subscribe(&connect) {
                        Ok(signals) => break signals,
                        Err(err) => tracing::warn!(%err, "cannot subscribe to the registry"),
                    }
                    failures += 1;
                };
                if connect.strong_count() == 0 {
                    return;
                }
                on_change(&[], 0);
            }
        });
        Ok(())
    }

    fn proxy(&self) -> Result<Proxy<'static>, RegistryError> {
        match &self.backend {
            Backend::Daemon { proxy, connect } => {
                let mut proxy = proxy.lock().unwrap_or_else(|e| e.into_inner());
                if proxy.connection().is_closed() {
                    *proxy = bind(&**connect).map_err(unavailable)?;
                }
                Ok(proxy.clone())
            }
            Backend::Direct(..) => unreachable!("direct handles never reach the proxy path"),
        }
    }
}

fn bind(connect: &dyn Fn() -> zbus::Result<Connection>) -> zbus::Result<Proxy<'static>> {
    let (name, path, iface) = (REGISTRY_BUS_NAME, REGISTRY_PATH, REGISTRY_IFACE);
    Proxy::new(&connect()?, name, path, iface)
}

/// What the registry says has changed, on a connection of its own.
fn subscribe(connect: &Connect) -> zbus::Result<Signals> {
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(REGISTRY_BUS_NAME)?
        .path(REGISTRY_PATH)?
        .interface(REGISTRY_IFACE)?
        .member("Changed")?
        .build();
    let conn = connect()?.into_inner();
    let limit = conn.method_timeout();
    zbus::block_on(Signals::subscribe(conn, REGISTRY_BUS_NAME, rule, limit))
}

fn encode_changes(changes: &[(String, Value)]) -> Vec<(String, u8, Vec<u8>)> {
    changes
        .iter()
        .map(|(path, value)| {
            let (tag, bytes) = encode_wire(value);
            (path.clone(), tag, bytes)
        })
        .collect()
}

fn encode_wire(value: &Value) -> (u8, Vec<u8>) {
    let mut bytes = Vec::new();
    value.encode(&mut bytes);
    (value.tag().as_u8(), bytes)
}

/// The value at `path`. One from a newer build is there all the same.
fn decode_wire(path: &str, tag: u8, bytes: &[u8]) -> Result<Value, RegistryError> {
    let corrupt = |reason: String| RegistryError::Corrupt {
        path: path.to_string(),
        reason,
    };
    let value = Value::decode(bytes).map_err(|err| corrupt(err.to_string()))?;
    if value.tag().as_u8() != tag {
        return Err(corrupt("its tag disagrees with its payload".to_string()));
    }
    Ok(value)
}

fn unavailable(err: zbus::Error) -> RegistryError {
    match err {
        zbus::Error::MethodError(name, _, _)
            if name.as_str() == "org.freedesktop.DBus.Error.UnknownMethod" =>
        {
            RegistryError::Unavailable(
                "the running registry daemon is older than this program: \
                 log out and in again to restart it"
                    .to_string(),
            )
        }
        zbus::Error::MethodError(name, detail, _) => {
            let msg = detail
                .map(|d| d.to_string())
                .unwrap_or_else(|| name.to_string());
            if let Some(known) = RegistryError::from_message(&msg) {
                known
            } else if msg.contains("no value at") {
                RegistryError::NotFound(msg)
            } else {
                RegistryError::Unavailable(msg)
            }
        }
        other => RegistryError::Unavailable(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::unavailable;

    /// The daemon runs until the session ends, so an upgrade leaves the old one.
    #[test]
    fn a_daemon_from_before_an_upgrade_is_named_as_such() {
        let call = zbus::message::Message::method_call("/", "Replace")
            .and_then(|call| call.build(&()))
            .expect("a message");
        let name = "org.freedesktop.DBus.Error.UnknownMethod";
        let err = zbus::Error::MethodError(
            name.try_into().expect("an error name"),
            Some("Unknown method 'Replace'".to_string()),
            call,
        );
        let said = unavailable(err).to_string();
        assert!(said.contains("log out and in again"), "{said}");
    }
}
