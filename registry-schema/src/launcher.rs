//! Launcher stores — pinned apps, tile groups, and per-app launch recency.
//!
//! `pinned` and `tile_groups` are fixed keys; recency is a **dynamic subtree**
//! (`/org/icedtea/launcher/recency/<app-id>/{count,last_seq}`) because the old
//! value was a map of tuples, which a one-level `Record` cannot hold (design
//! §"Per-data model", resolved open point 1).

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use icedtea_registry::path::{MAX_SEGMENT_LEN, decode_segment, encode_segment};
use icedtea_registry::{KeySpec, Registry, RegistryError, Tag, Value};

use crate::{as_record_list, as_str, as_str_list, as_u64, fixed, spec};

pub const PINNED: &str = "/org/icedtea/launcher/pinned";
/// App ids pinned to the taskbar, in pin order.
pub const TASKBAR_PINNED: &str = "/org/icedtea/launcher/taskbar_pinned";
pub const TILE_GROUPS: &str = "/org/icedtea/launcher/tile_groups";
pub const RECENCY_ROOT: &str = "/org/icedtea/launcher/recency";

pub fn specs() -> Vec<KeySpec> {
    vec![
        spec(
            PINNED,
            Tag::StrList,
            Value::StrList(Vec::new()),
            "Pinned app ids in tile order.",
        ),
        spec(
            TASKBAR_PINNED,
            Tag::StrList,
            Value::StrList(Vec::new()),
            "App ids pinned to the taskbar, in pin order.",
        ),
        spec(
            TILE_GROUPS,
            Tag::RecordList,
            Value::RecordList(Vec::new()),
            "Tile groups: records of {name, ids, size}.",
        ),
    ]
}

/// One named tile group. Mirrors the old `config::TileGroup` / shell type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TileGroup {
    pub name: String,
    pub ids: Vec<String>,
    #[serde(default = "default_tile_size")]
    pub size: u32,
}

pub fn default_tile_size() -> u32 {
    1
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LauncherConfig {
    pub pinned: Vec<String>,
    pub tile_groups: Vec<TileGroup>,
    pub recency: HashMap<String, (u64, u64)>,
    /// App ids pinned to the taskbar, in pin order. Absent (as in an imported
    /// pre-registry database) means none.
    #[serde(default)]
    pub taskbar_pinned: Vec<String>,
}

/// One key per app, holding `Record{count, last_seq}`. A record at the app node
/// (rather than `/<app>/count` leaves) means `List(RECENCY_ROOT, false)` sees
/// every app directly — leaves under a non-stored intermediate node would be
/// invisible to a non-recursive listing. An id is any file name, so it is
/// percent-encoded; a plain one is itself.
pub fn recency_path(app_id: &str) -> String {
    format!("{RECENCY_ROOT}/{}", encode_segment(app_id))
}

fn recency_record(count: u64, last_seq: u64) -> Value {
    let mut row = std::collections::BTreeMap::new();
    row.insert("count".to_string(), Value::Uint(count));
    row.insert("last_seq".to_string(), Value::Uint(last_seq));
    Value::Record(row)
}

fn tile_group_to_record(group: &TileGroup) -> std::collections::BTreeMap<String, Value> {
    let mut row = std::collections::BTreeMap::new();
    row.insert("name".to_string(), Value::Str(group.name.clone()));
    row.insert("ids".to_string(), Value::StrList(group.ids.clone()));
    row.insert("size".to_string(), Value::Uint(group.size as u64));
    row
}

fn record_to_tile_group(
    row: std::collections::BTreeMap<String, Value>,
) -> Result<TileGroup, RegistryError> {
    let name = row
        .get("name")
        .cloned()
        .map(|v| as_str(v, TILE_GROUPS))
        .transpose()?
        .unwrap_or_default();
    let ids = row
        .get("ids")
        .cloned()
        .map(|v| as_str_list(v, TILE_GROUPS))
        .transpose()?
        .unwrap_or_default();
    let size = row
        .get("size")
        .cloned()
        .map(|v| as_u64(v, TILE_GROUPS))
        .transpose()?
        .map(|n| n as u32)
        .unwrap_or_else(default_tile_size);
    Ok(TileGroup { name, ids, size })
}

/// One recency row's `(count, last_seq)`.
fn recency_of(
    row: &std::collections::BTreeMap<String, Value>,
    path: &str,
) -> Result<(u64, u64), RegistryError> {
    let field = |name: &str| {
        row.get(name)
            .cloned()
            .map_or(Ok(0), |value| as_u64(value, path))
    };
    Ok((field("count")?, field("last_seq")?))
}

impl LauncherConfig {
    pub fn load(reg: &Registry) -> Result<LauncherConfig, RegistryError> {
        let recency = crate::rows(reg, RECENCY_ROOT, |_, row, path| recency_of(&row, path))?
            .into_iter()
            .map(|(name, launches)| (decode_segment(&name), launches))
            .collect();
        Ok(LauncherConfig {
            pinned: fixed(reg, PINNED, as_str_list)?,
            tile_groups: fixed(reg, TILE_GROUPS, as_record_list)?
                .into_iter()
                .filter_map(|row| {
                    record_to_tile_group(row)
                        .inspect_err(
                            |err| tracing::warn!(%err, "skipping an unreadable tile group"),
                        )
                        .ok()
                })
                .collect(),
            recency,
            taskbar_pinned: fixed(reg, TASKBAR_PINNED, as_str_list)?,
        })
    }

    pub fn entries(&self) -> Vec<(String, Value)> {
        let mut entries = vec![
            (PINNED.to_string(), Value::StrList(self.pinned.clone())),
            (
                TASKBAR_PINNED.to_string(),
                Value::StrList(self.taskbar_pinned.clone()),
            ),
            (
                TILE_GROUPS.to_string(),
                Value::RecordList(self.tile_groups.iter().map(tile_group_to_record).collect()),
            ),
        ];
        let mut apps: Vec<_> = self.recency.iter().collect();
        apps.sort_by_key(|(id, _)| (*id).clone());
        for (app_id, (count, last_seq)) in apps {
            // One the registry has no path for is not remembered. Written, it
            // would have all the others refused.
            if encode_segment(app_id).len() > MAX_SEGMENT_LEN {
                tracing::warn!(
                    app_id,
                    "the launches of an app with so long an id are not saved"
                );
                continue;
            }
            entries.push((recency_path(app_id), recency_record(*count, *last_seq)));
        }
        entries
    }

    /// Persist, replacing the whole launcher subtree: the fixed keys are set and
    /// the recency subtree is rewritten, so a removed app does not leave a
    /// dangling recency row.
    pub fn save(&self, reg: &Registry) -> Result<Vec<String>, RegistryError> {
        crate::write(reg, &[RECENCY_ROOT], self.entries())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tile_groups_round_trip_through_records() {
        let group = TileGroup {
            name: "Web".into(),
            ids: vec!["firefox".into(), "chromium".into()],
            size: 2,
        };
        let back = record_to_tile_group(tile_group_to_record(&group)).unwrap();
        assert_eq!(back, group);
    }

    /// Nobody reading along sees a save take away what it is about to write, so
    /// neither does the next session when the save is cut short. What has gone
    /// from the config does go.
    #[test]
    fn a_save_never_takes_away_what_it_keeps() {
        let schema = icedtea_registry::Schema::new(crate::first_party_schema()).unwrap();
        let store = icedtea_registry::Store::in_memory(schema).unwrap();
        let reg = Registry::direct(std::sync::Arc::new(std::sync::Mutex::new(store)));
        let config = |apps: &[&str]| LauncherConfig {
            recency: apps.iter().map(|app| (app.to_string(), (1, 1))).collect(),
            ..LauncherConfig::default()
        };
        config(&["foot", "vim"]).save(&reg).unwrap();

        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let mut missing = 0;
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    let stored = reg.get_stored(&recency_path("foot")).unwrap();
                    missing += usize::from(stored.is_none());
                }
                missing
            });
            for _ in 0..500 {
                config(&["foot"]).save(&reg).unwrap();
            }
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            assert_eq!(reader.join().unwrap(), 0, "times it was not there");
        });
        assert!(reg.get_stored(&recency_path("vim")).unwrap().is_none());
    }

    /// A daemon from before the key existed has no default for it.
    #[test]
    fn a_daemon_without_the_taskbar_key_still_loads_the_rest() {
        let old = icedtea_registry::Schema::new(
            crate::first_party_schema()
                .into_iter()
                .filter(|spec| spec.path != TASKBAR_PINNED)
                .collect(),
        )
        .unwrap();
        let store = icedtea_registry::Store::in_memory(old).unwrap();
        let reg = Registry::direct(std::sync::Arc::new(std::sync::Mutex::new(store)));
        assert!(
            LauncherConfig::load(&reg)
                .unwrap()
                .taskbar_pinned
                .is_empty()
        );
    }

    #[test]
    fn an_unreadable_row_costs_only_itself() {
        let store = icedtea_registry::Store::in_memory(crate::schema()).unwrap();
        let reg = Registry::direct(std::sync::Arc::new(std::sync::Mutex::new(store)));
        let group = TileGroup {
            name: "Web".into(),
            ids: vec!["firefox".into()],
            size: 2,
        };
        let config = LauncherConfig {
            pinned: vec!["firefox".into()],
            tile_groups: vec![group.clone()],
            recency: HashMap::from([("foot".to_string(), (3, 7))]),
            ..LauncherConfig::default()
        };
        config.save(&reg).unwrap();
        let mut bad = tile_group_to_record(&group);
        bad.insert("size".to_string(), Value::Str("big".into()));
        reg.set_many(&[
            (recency_path("bad"), Value::Str("not a record".into())),
            (
                TILE_GROUPS.to_string(),
                Value::RecordList(vec![bad, tile_group_to_record(&group)]),
            ),
        ])
        .unwrap();
        let back = LauncherConfig::load(&reg).unwrap();
        assert_eq!(back.pinned, config.pinned);
        assert_eq!(back.tile_groups, config.tile_groups);
        assert_eq!(back.recency, config.recency);
        back.save(&reg).unwrap();
        assert!(
            reg.get(&recency_path("bad")).is_err(),
            "and saving drops it"
        );
    }

    #[test]
    fn taskbar_pins_round_trip_and_default_to_empty() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            icedtea_registry::Store::open(&dir.path().join("registry.redb"), crate::schema())
                .unwrap();
        let reg = Registry::direct(std::sync::Arc::new(std::sync::Mutex::new(store)));
        assert!(
            LauncherConfig::load(&reg)
                .unwrap()
                .taskbar_pinned
                .is_empty()
        );

        let config = LauncherConfig {
            taskbar_pinned: vec!["firefox".into(), "foot".into()],
            ..LauncherConfig::default()
        };
        config.save(&reg).unwrap();
        let back = LauncherConfig::load(&reg).unwrap();
        assert_eq!(back.taskbar_pinned, config.taskbar_pinned);
        assert!(back.pinned.is_empty(), "the taskbar's pins are their own");
    }

    /// An app's id is any file name, and one there is no room for is left out.
    // Mutation check: do not encode it, do not decode it, or write one that is too
    // long.
    #[test]
    fn launches_are_kept_by_any_id_that_fits() {
        let store = icedtea_registry::Store::in_memory(crate::schema()).unwrap();
        let reg = Registry::direct(std::sync::Arc::new(std::sync::Mutex::new(store)));
        let (fits, too_long) = ("я".repeat(21), "я".repeat(22));
        let ids = [
            "foot",
            "org.gnome.Maps",
            "My App",
            "Notepad++",
            "50%20",
            &fits,
        ];
        let mut config = LauncherConfig {
            pinned: vec![too_long.clone()],
            recency: ids.iter().map(|id| (id.to_string(), (1, 2))).collect(),
            ..LauncherConfig::default()
        };
        let expected = config.clone();
        config.recency.insert(too_long, (3, 4));
        config.save(&reg).unwrap();
        assert_eq!(LauncherConfig::load(&reg).unwrap(), expected);
        assert_eq!(
            recency_path("org.gnome.Maps"),
            format!("{RECENCY_ROOT}/org.gnome.Maps"),
            "where those of before are"
        );
    }
}
