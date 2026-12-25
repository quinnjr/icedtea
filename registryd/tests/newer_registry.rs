//! A registry daemon of a newer build, which has values that this one cannot read.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use icedtea_registry::{REGISTRY_BUS_NAME, REGISTRY_PATH, Registry, RegistryError, Value};
use icedtea_registry_schema::{Config, damaged, launcher, schema};
use zbus::blocking::connection::Builder;
use zbus::fdo;

type Rows = Arc<Mutex<BTreeMap<String, (u8, Vec<u8>)>>>;

struct Newer {
    rows: Rows,
    /// It is being started again.
    fails: Arc<AtomicBool>,
}

fn encoded(value: &Value) -> (u8, Vec<u8>) {
    let mut bytes = Vec::new();
    value.encode(&mut bytes);
    (value.tag().as_u8(), bytes)
}

fn is_under(root: &str, path: &str) -> bool {
    path.strip_prefix(root)
        .is_some_and(|rest| rest.starts_with('/'))
}

#[zbus::interface(name = "org.icedtea.Registry")]
impl Newer {
    fn get(&self, path: &str) -> fdo::Result<(u8, Vec<u8>, bool)> {
        if let Some((tag, bytes)) = self.rows.lock().unwrap().get(path).cloned() {
            return Ok((tag, bytes, false));
        }
        let known = schema();
        let not_found = || fdo::Error::Failed(RegistryError::NotFound(path.into()).to_string());
        let (tag, bytes) = encoded(&known.get(path).ok_or_else(not_found)?.default);
        Ok((tag, bytes, true))
    }

    fn get_stored(&self, path: &str) -> fdo::Result<(bool, u8, Vec<u8>)> {
        if self.fails.load(Ordering::SeqCst) {
            return Err(fdo::Error::Failed("not now".to_string()));
        }
        let row = self.rows.lock().unwrap().get(path).cloned();
        Ok(row.map_or((false, 0, Vec::new()), |(tag, bytes)| (true, tag, bytes)))
    }

    fn list(&self, prefix: &str, recurse: bool) -> Vec<(String, u8)> {
        let rows = self.rows.lock().unwrap();
        let depth = |path: &str| path.matches('/').count();
        let is_listed =
            |path: &str| is_under(prefix, path) && (recurse || depth(path) == depth(prefix) + 1);
        let listed = rows.iter().filter(|(path, _)| is_listed(path));
        listed
            .map(|(path, (tag, _))| (path.clone(), *tag))
            .collect()
    }

    fn dump(&self, prefix: &str) -> Vec<(String, u8, Vec<u8>)> {
        let rows = self.rows.lock().unwrap();
        let under = rows.iter().filter(|(path, _)| is_under(prefix, path));
        under
            .map(|(path, (tag, bytes))| (path.clone(), *tag, bytes.clone()))
            .collect()
    }

    fn seq(&self) -> u64 {
        1
    }

    /// It can read all there is, and does as it is told.
    #[zbus(name = "Commit")]
    fn commit_batch(
        &self,
        roots: Vec<String>,
        changes: Vec<(String, u8, Vec<u8>)>,
        unset: Vec<String>,
        _since: (bool, u64),
    ) -> u64 {
        let mut rows = self.rows.lock().unwrap();
        rows.retain(|path, _| {
            !roots.iter().any(|root| is_under(root, path)) && !unset.contains(path)
        });
        for (path, tag, bytes) in changes {
            rows.insert(path, (tag, bytes));
        }
        2
    }
}

/// Such a value costs only itself, is named as damaged, and is still there after each save,
/// the rest of which works. That the daemon does not answer is no such value.
// Mutation check: have any of the calls fail with another error for it; do not look before a
// save; look only at what is set; take each failure for such a value.
#[test]
fn what_only_a_newer_daemon_can_read_is_named_and_kept() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    private_bus::point_session_bus_at(&bus.address);
    let recency = |app: &str| format!("{}/{app}", launcher::RECENCY_ROOT);
    let close = "/org/icedtea/keybindings/close".to_string();
    let newer = [
        close.clone(),
        recency("newer"),
        launcher::TILE_GROUPS.to_string(),
    ];
    // A type that is new, and a tag that does not tell the type.
    let unknown = |path: &String| (path.clone(), (250, vec![250, 1]));
    let mut stored: BTreeMap<_, _> = newer.iter().map(unknown).collect();
    let (_, bytes) = encoded(&Value::Bool(true));
    stored.insert(recency("newer"), (1, bytes));
    let rows: Rows = Arc::new(Mutex::new(stored.clone()));
    let fails = Arc::new(AtomicBool::new(false));
    let daemon = Newer {
        rows: Arc::clone(&rows),
        fails: Arc::clone(&fails),
    };
    let _daemon = Builder::address(bus.address.as_str())
        .and_then(|builder| builder.serve_at(REGISTRY_PATH, daemon))
        .and_then(|builder| builder.name(REGISTRY_BUS_NAME))
        .and_then(|builder| builder.build())
        .expect("a registry");
    let registry = Registry::connect().expect("a registry");
    let are_kept = || {
        let rows = rows.lock().unwrap();
        stored
            .iter()
            .all(|(path, value)| rows.get(path) == Some(value))
    };

    let opened = Config::load(&registry).expect("the rest");
    assert_eq!(damaged(&registry).as_deref(), Ok(&newer[..]));
    for path in &newer {
        let read = registry.get_stored(path);
        assert!(
            matches!(read, Err(RegistryError::Corrupt { .. })),
            "{read:?}"
        );
        let set = registry.set(path, &Value::Null);
        assert!(matches!(set, Err(RegistryError::Corrupt { .. })), "{set:?}");
        let set = registry.set_many(&[(path.clone(), Value::Null)]);
        assert!(matches!(set, Err(RegistryError::Corrupt { .. })), "{set:?}");
    }

    let mut mine = opened.clone();
    mine.appearance.palette.accent = "#123456".to_string();
    let combo = mine.keybindings.values().next().expect("one").clone();
    mine.keybindings.insert("close".to_string(), combo);
    mine.launcher.pinned = vec!["foot".to_string()];
    mine.launcher.recency.insert("foot".to_string(), (1, 2));
    mine.launcher.tile_groups.push(launcher::TileGroup {
        name: "mine".to_string(),
        ids: Vec::new(),
        size: 1,
    });

    fails.store(true, Ordering::SeqCst);
    mine.save_changes(&[&opened], &registry)
        .expect_err("not now");
    fails.store(false, Ordering::SeqCst);
    assert_eq!(
        rows.lock().unwrap().len(),
        newer.len(),
        "nothing was written"
    );

    let left = mine.save_changes(&[&opened], &registry);
    assert_eq!(left.as_deref(), Ok(&[close][..]));
    let left = mine.launcher.save_changes(&opened.launcher, &registry);
    assert_eq!(
        left.as_deref(),
        Ok(&[launcher::TILE_GROUPS.to_string()][..])
    );
    let saved = Config::load(&registry).expect("the rest");
    assert_eq!(saved.appearance.palette.accent, "#123456");
    assert_eq!(saved.launcher.pinned, ["foot"]);
    assert_eq!(saved.launcher.recency, mine.launcher.recency);
    assert!(are_kept());

    // One that was changed by a newer program since it was read, and is to be removed.
    let foot = rows
        .lock()
        .unwrap()
        .insert(recency("foot"), (250, vec![250, 1]));
    let removes = opened.launcher.save_changes(&saved.launcher, &registry);
    assert_eq!(removes.as_deref(), Ok(&[][..]));
    let kept = rows
        .lock()
        .unwrap()
        .insert(recency("foot"), foot.expect("it was saved"));
    assert_eq!(kept, Some((250, vec![250, 1])));

    // One that begins anew, and so removes what it does not have.
    saved.save(&registry).expect("save");
    opened.save(&registry).expect("save");
    assert!(are_kept());
    assert_eq!(Config::load(&registry).as_ref(), Ok(&opened));
}
