//! One-shot importer from the pre-registry `config.redb`.
//!
//! This reads the old redb file directly (its table and key names are frozen —
//! they are the *old* format and must never change) and produces the
//! `(path, Value)` entries the registry would hold. It does not depend on
//! `icedtea-config`, so that crate can be deleted the moment the cutover lands.
//!
//! Two semantics are carried over deliberately (design §"Migration"):
//!
//! * a corrupt or unopenable file yields `Err`, and the caller decides to start
//!   on schema defaults rather than lose data silently;
//! * the A3 power-key backfill runs once, gated on the **fixed** boundary the
//!   old config used (`2`), never on a live version — so a user who removed a
//!   power binding does not get it resurrected.

use std::collections::BTreeMap;
use std::path::Path;

use redb::backends::InMemoryBackend;
use redb::{Database, ReadableDatabase, StorageBackend, TableDefinition, TableError};

use icedtea_registry::store::{catch_unwind_silently, panic_message};
use icedtea_registry::{RegistryError, Value};

use crate::{appearance, behavior, displays, keybindings, launcher, power, workspaces};

const T_META: TableDefinition<&'static str, &'static [u8]> = TableDefinition::new("meta");
const T_APPEARANCE: TableDefinition<&'static str, &'static [u8]> =
    TableDefinition::new("appearance");
const T_BEHAVIOR: TableDefinition<&'static str, &'static [u8]> = TableDefinition::new("behavior");
const T_POWER: TableDefinition<&'static str, &'static [u8]> = TableDefinition::new("power");
const T_WORKSPACES: TableDefinition<&'static str, &'static [u8]> =
    TableDefinition::new("workspaces");
const T_DISPLAYS: TableDefinition<&'static str, &'static [u8]> = TableDefinition::new("displays");
const T_LAUNCHER: TableDefinition<&'static str, &'static [u8]> = TableDefinition::new("launcher");
const T_KEYBINDINGS: TableDefinition<&'static str, &'static [u8]> =
    TableDefinition::new("keybindings");

const K_SCHEMA_VERSION: &str = "schema_version";
const K_ACTION_PREFIX: &str = "action:";

/// The fixed A3 boundary from `icedtea-config`. Gating on this literal (not a
/// live version) is what makes the backfill one-time.
const A3_SCHEMA_VERSION: u64 = 2;

/// What an old file holds.
#[derive(Debug)]
pub struct OldConfig {
    /// As they are stored in the registry. Never empty.
    pub entries: Vec<(String, Value)>,
    /// Whether it has shortcuts, readable or not. Those of `entries` are the defaults
    /// if not.
    pub has_shortcuts: bool,
}

/// Read a whole `config.redb` into registry entries. A file that is missing, broken or
/// without any settings is an error.
///
/// What is there and cannot be read has neither its default nor none if that is a
/// shortcut, the locker or the idle timeout, which would be no lock: it is a record
/// without anything in it, which is damaged at each of these places.
///
/// The file itself is only read. redb repairs one that was not closed properly,
/// so it is given a copy to work on.
pub fn import_config_db(path: &Path) -> Result<OldConfig, RegistryError> {
    let bytes = std::fs::read(path).map_err(storage_err)?;
    // redb asserts on some broken files, and not only while opening them.
    catch_unwind_silently(move || read_config(&bytes)).unwrap_or_else(|payload| {
        Err(storage_err(format!(
            "redb panicked: {}",
            panic_message(&*payload)
        )))
    })
}

fn read_config(bytes: &[u8]) -> Result<OldConfig, RegistryError> {
    let copy = InMemoryBackend::new();
    copy.set_len(bytes.len() as u64).map_err(storage_err)?;
    copy.write(0, bytes).map_err(storage_err)?;
    let db = Database::builder()
        .create_with_backend(copy)
        .map_err(storage_err)?;
    let read = db.begin_read().map_err(storage_err)?;

    let mut entries = Vec::new();

    if let Some(a) = read_json::<appearance::Appearance>(&read, T_APPEARANCE, "appearance")? {
        let mut stored = a.entries();
        let height = u64::try_from(a.bar_height).unwrap_or_default();
        if appearance::chosen_before(height).is_none() {
            stored.retain(|(path, _)| path != appearance::BAR_HEIGHT);
        }
        entries.extend(stored);
    }
    if let Some(b) = read_json::<behavior::Behavior>(&read, T_BEHAVIOR, "behavior")? {
        entries.extend(b.entries());
    }
    match read_section::<power::Power>(&read, T_POWER, "power")? {
        // That there is no locker was written for everyone who had set none.
        Some(Ok(p)) => entries.extend(
            p.entries()
                .into_iter()
                .filter(|(path, value)| path != power::LOCKER_COMMAND || *value != Value::Null),
        ),
        // To lock before sleep is the default.
        Some(Err(())) => entries.extend(
            [power::LOCKER_COMMAND, power::LOCK_IDLE_TIMEOUT_MS]
                .map(|path| (path.to_string(), damaged())),
        ),
        None => {}
    }
    if let Some(names) = read_json::<Vec<String>>(&read, T_WORKSPACES, "workspaces")?
        && !names.is_empty()
    {
        entries.push((workspaces::NAMES.to_string(), Value::StrList(names)));
    }
    if let Some(displays) =
        read_json::<Vec<icedtea_contract::DisplayConfig>>(&read, T_DISPLAYS, "displays")?
    {
        // As it was stored then: with `x` and `y`, which today's does not know.
        let displays = displays.into_iter().map(displays::DisplayConfig::from);
        entries.extend(displays.flat_map(|d| d.entries()));
    }
    if let Some(launcher) = read_json::<launcher::LauncherConfig>(&read, T_LAUNCHER, "launcher")? {
        entries.extend(launcher.entries());
    }

    // Keybindings: the stored set replaces the defaults wholesale, exactly as
    // the old read path did; an absent/empty table means the defaults.
    let (mut bindings, unreadable) = read_keybindings(&read)?;
    let has_shortcuts = !bindings.is_empty() || !unreadable.is_empty();
    if entries.is_empty() && !has_shortcuts {
        return Err(storage_err("it holds no settings"));
    }
    if !has_shortcuts {
        bindings = keybindings::early_default_bindings();
    }
    backfill_power_keys(&read, &mut bindings, &unreadable)?;
    let mut rows: BTreeMap<String, Value> =
        keybindings::entries(bindings.iter().map(|(action, combo)| (action, combo)))
            .into_iter()
            .collect();
    for later in keybindings::LATER {
        if !bindings.iter().any(|(action, _)| action == later) {
            // Not removed: there was none then.
            rows.remove(&keybindings::path_for(later));
        }
    }
    for action in &unreadable {
        rows.insert(keybindings::path_for(action), damaged());
    }
    entries.extend(rows);

    Ok(OldConfig {
        entries,
        has_shortcuts,
    })
}

/// The keybindings, and the actions of those that cannot be read. How many there are is
/// stored as well, as `action_count`, but they say that themselves.
#[allow(
    clippy::type_complexity,
    reason = "it is taken apart where it is called"
)]
fn read_keybindings(
    read: &redb::ReadTransaction,
) -> Result<(Vec<(String, keybindings::KeyCombo)>, Vec<String>), RegistryError> {
    let table = match read.open_table(T_KEYBINDINGS) {
        Ok(table) => table,
        Err(TableError::TableDoesNotExist(_)) => return Ok((Vec::new(), Vec::new())),
        Err(err) => return Err(storage_err(err)),
    };
    let mut out = Vec::new();
    let mut unreadable = Vec::new();
    let cursor = table.range(K_ACTION_PREFIX..).map_err(storage_err)?;
    for entry in cursor {
        let (key, value) = entry.map_err(storage_err)?;
        let Some(action) = key.value().strip_prefix(K_ACTION_PREFIX) else {
            continue;
        };
        match serde_json::from_slice::<keybindings::KeyCombo>(value.value()) {
            Ok(combo) => out.push((action.to_string(), combo)),
            Err(err) => {
                tracing::error!(%action, %err, "an old keybinding cannot be read");
                unreadable.push(action.to_string());
            }
        }
    }
    Ok((out, unreadable))
}

/// The A3 migration, carried over verbatim in intent: a pre-A3 config whose
/// stored keybindings predate the power keys regains them, unless the action is
/// already bound or its chord is taken by another action.
///
/// Keys are compared by keysym, as `icedtea-config` did: the default is
/// `XF86_PowerOff`, and the settings app wrote `KEY_XF86PowerOff`.
fn backfill_power_keys(
    read: &redb::ReadTransaction,
    bindings: &mut Vec<(String, keybindings::KeyCombo)>,
    unreadable: &[String],
) -> Result<(), RegistryError> {
    let version = match read.open_table(T_META) {
        Ok(table) => table
            .get(K_SCHEMA_VERSION)
            .map_err(storage_err)?
            .map(|v| serde_json::from_slice::<u64>(v.value())),
        Err(TableError::TableDoesNotExist(_)) => None,
        Err(err) => return Err(storage_err(err)),
    };
    let pre_a3 = match version {
        None => true,
        Some(Ok(v)) => v < A3_SCHEMA_VERSION,
        // One that was removed must not come back.
        Some(Err(err)) => {
            tracing::error!(%err, "the version of the old settings cannot be read");
            false
        }
    };
    if !pre_a3 {
        return Ok(());
    }
    for (action, key) in keybindings::POWER_KEY_BINDINGS {
        if bindings.iter().any(|(a, _)| a == action) || unreadable.iter().any(|a| a == action) {
            continue;
        }
        let candidate = keybindings::KeyCombo {
            modifiers: Vec::new(),
            key: key.to_string(),
        };
        if bindings
            .iter()
            .any(|(_, combo)| combo.is_same_as(&candidate))
        {
            continue;
        }
        bindings.push((action.to_string(), candidate));
    }
    Ok(())
}

fn damaged() -> Value {
    Value::Record(BTreeMap::new())
}

/// The section, if it can be read.
fn read_json<T: serde::de::DeserializeOwned>(
    read: &redb::ReadTransaction,
    table: TableDefinition<&'static str, &'static [u8]>,
    key: &'static str,
) -> Result<Option<T>, RegistryError> {
    Ok(read_section(read, table, key)?.and_then(Result::ok))
}

/// The section, if it is there. One that cannot be read is logged.
fn read_section<T: serde::de::DeserializeOwned>(
    read: &redb::ReadTransaction,
    table: TableDefinition<&'static str, &'static [u8]>,
    key: &'static str,
) -> Result<Option<Result<T, ()>>, RegistryError> {
    let table = match read.open_table(table) {
        Ok(table) => table,
        Err(TableError::TableDoesNotExist(_)) => return Ok(None),
        Err(err) => return Err(storage_err(err)),
    };
    let Some(bytes) = table.get(key).map_err(storage_err)? else {
        return Ok(None);
    };
    match serde_json::from_slice(bytes.value()) {
        Ok(section) => Ok(Some(Ok(section))),
        Err(err) => {
            tracing::error!(section = key, %err, "old settings cannot be read; their defaults apply");
            Ok(Some(Err(())))
        }
    }
}

fn storage_err<E: std::fmt::Display>(err: E) -> RegistryError {
    RegistryError::Storage(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The displays of an old file, as it has them, stay where they were.
    // Mutation check: read them like those of today, which have no `x` and `y` of their own.
    #[test]
    fn old_displays_keep_their_places() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.redb");
        let db = Database::create(&path).unwrap();
        let write = db.begin_write().unwrap();
        let rows = r#"[
            {"name":"eDP-1","enabled":true,"width":1920,"height":1080,"refresh_mhz":60000,
             "x":2560,"y":360,"scale":1.0,"transform":0},
            {"name":"DP-1","enabled":false,"width":2560,"height":1440,"refresh_mhz":144000,
             "x":0,"y":0,"scale":1.5,"transform":1}]"#;
        let mut table = write.open_table(T_DISPLAYS).unwrap();
        table.insert("displays", rows.as_bytes()).unwrap();
        drop(table);
        write.commit().unwrap();
        drop(db);

        let entries = import_config_db(&path).unwrap().entries;
        let read = |name: &str| {
            let at = displays::output_root(name);
            let row = entries.iter().find(|(path, _)| *path == at);
            let Some((_, Value::Record(row))) = row.cloned() else {
                panic!("no {name}: {entries:?}");
            };
            displays::DisplayConfig::from_record(name, row).unwrap()
        };
        let (panel, other) = (read("eDP-1"), read("DP-1"));
        assert_eq!(panel.place, Some((2560, 360)));
        assert_eq!((panel.width, panel.scale, panel.enabled), (1920, 1.0, true));
        assert_eq!(other.place, Some((0, 0)));
        assert_eq!((other.width, other.scale, other.transform), (2560, 1.5, 1));
        assert!(!other.enabled);
    }
}
