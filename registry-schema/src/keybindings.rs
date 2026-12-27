//! Keybindings — a **dynamic** domain: one key per action, so there is no
//! `KeySpec` (the action names are not known at build time). Typed helpers
//! instead, over the open fallback.
//!
//! What is stored goes over the defaults, action by action: an action without a
//! row has its default. One whose binding the user removed has a row that says so
//! ([`KeyCombo::unbound`]).

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use icedtea_registry::{KeySpec, Registry, RegistryError, Value};

use crate::{as_str, as_str_list, keys};

pub const ROOT: &str = "/org/icedtea/keybindings";

/// The A3 power-key bindings that a pre-A3 config must be backfilled with.
/// Kept here (not in `icedtea-config`, which is going away) so the migration
/// and the tests share one source.
pub const POWER_KEY_BINDINGS: [(&str, &str); 3] = [
    ("spawn:icedtea-session lock", "XF86_PowerOff"),
    ("spawn:icedtea-session suspend", "XF86_Sleep"),
    ("spawn:icedtea-session hibernate", "XF86_Hibernate"),
];

/// Opens and closes the start menu. No settings from before there were rows for removed
/// shortcuts know of it, and so that they lack it says nothing.
pub const START_MENU: &str = "start_menu";
/// Opens and closes the notification area for the keyboard. The same goes for it.
pub const TRAY: &str = "tray";
/// Those that came with rows for removed shortcuts, or after.
pub const LATER: [&str; 2] = [START_MENU, TRAY];

/// Action names are arbitrary (`snap:right`, `spawn:icedtea-session lock`), so
/// the segment is percent-encoded — the grammar stays strict, the name stays
/// lossless.
pub fn path_for(action: &str) -> String {
    format!("{ROOT}/{}", icedtea_registry::path::encode_segment(action))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyCombo {
    pub modifiers: Vec<String>,
    pub key: String,
}

impl KeyCombo {
    /// The stored form of an action that has no binding though there is a default.
    #[must_use]
    pub fn unbound() -> KeyCombo {
        KeyCombo {
            modifiers: Vec::new(),
            key: String::new(),
        }
    }

    /// Whether both are the same keys to press, however they are written: `XF86_PowerOff` is
    /// `KEY_XF86PowerOff`, and the modifiers are a set.
    #[must_use]
    pub fn is_same_as(&self, other: &KeyCombo) -> bool {
        let has_all = |one: &KeyCombo, other: &KeyCombo| {
            let mut all = one.modifiers.iter();
            all.all(|modifier| other.modifiers.contains(modifier))
        };
        let keysym = keys::key_name_to_keysym;
        // Names that no key has are all 0.
        let is_same_key = match (keysym(&self.key), keysym(&other.key)) {
            (0, 0) => self.key == other.key,
            (one, other) => one == other,
        };
        is_same_key && has_all(self, other) && has_all(other, self)
    }

    fn is_unbound(&self) -> bool {
        self.key.is_empty()
    }

    pub fn record(&self) -> std::collections::BTreeMap<String, Value> {
        let mut row = std::collections::BTreeMap::new();
        row.insert(
            "modifiers".to_string(),
            Value::StrList(self.modifiers.clone()),
        );
        row.insert("key".to_string(), Value::Str(self.key.clone()));
        row
    }

    pub fn from_record(
        row: &std::collections::BTreeMap<String, Value>,
        path: &str,
    ) -> Result<KeyCombo, RegistryError> {
        let modifiers = row
            .get("modifiers")
            .cloned()
            .map(|v| as_str_list(v, path))
            .transpose()?
            .unwrap_or_default();
        // Only a key that is there and empty says that the action has none.
        let key = row
            .get("key")
            .cloned()
            .ok_or_else(|| RegistryError::Corrupt {
                path: path.to_string(),
                reason: "a keybinding without a key".to_string(),
            })?;
        let key = as_str(key, path)?;
        Ok(KeyCombo { modifiers, key })
    }
}

/// The bindings there are: the stored ones, and the defaults of the actions that
/// have none. A stored one that cannot be read is no binding, nor is the default
/// in its place: it is not known that the user wants that.
pub fn load(reg: &Registry) -> Result<HashMap<String, KeyCombo>, RegistryError> {
    let stored = reg.list(ROOT, false)?;
    let mut bindings: HashMap<String, KeyCombo> = load_all(reg)?.into_iter().collect();
    for (action, combo) in default_bindings() {
        let path = path_for(&action);
        let is_stored = stored.iter().any(|(at, _)| *at == path);
        if !is_stored && !bindings.contains_key(&action) {
            bindings.insert(action, combo);
        }
    }
    bindings.retain(|_, combo| !combo.is_unbound());
    Ok(bindings)
}

/// What stores `bindings`: a row for each, and one for every default that is not
/// among them.
pub fn entries<'a>(
    bindings: impl IntoIterator<Item = (&'a String, &'a KeyCombo)>,
) -> Vec<(String, Value)> {
    let mut entries: Vec<(String, Value)> = bindings
        .into_iter()
        .map(|(action, combo)| (path_for(action), Value::Record(combo.record())))
        .collect();
    let stored: Vec<String> = entries.iter().map(|(path, _)| path.clone()).collect();
    entries.extend(unbound_defaults(&stored));
    entries
}

/// The rows that unbind every default that has none at `stored`.
fn unbound_defaults(stored: &[String]) -> Vec<(String, Value)> {
    default_bindings()
        .iter()
        .map(|(action, _)| path_for(action))
        .filter(|path| !stored.contains(path))
        .map(|path| (path, Value::Record(KeyCombo::unbound().record())))
        .collect()
}

/// The rows to add to `stored`, the paths of all there is in a registry from before
/// [`KeyCombo::unbound`].
///
/// The defaults counted only while no binding was stored. Settings, and the import,
/// therefore stored all the bindings there were, so a default that is missing
/// from those had been removed. But a few that were set one by one, with
/// `registry set`, say nothing of the others, whose defaults were lost only by
/// mistake. Two things tell a whole set: it has at least half of the defaults, or
/// at least half of the appearance and behavior is stored too, all of which
/// Settings and the import wrote along with it.
#[must_use]
pub fn removed_before_unbound(stored: &[String]) -> Vec<(String, Value)> {
    let root = format!("{ROOT}/");
    if !stored.iter().any(|path| path.starts_with(&root)) {
        return Vec::new();
    }
    let mut removed = unbound_defaults(stored);
    removed.retain(|(path, _)| !LATER.iter().any(|action| *path == path_for(action)));
    let mut along = crate::appearance::specs();
    along.extend(crate::behavior::specs());
    let along_stored = along
        .iter()
        .filter(|spec| stored.iter().any(|path| path == spec.path));
    let is_whole = removed.len() * 2 <= early_default_bindings().len()
        || along_stored.count() * 2 >= along.len();
    if is_whole { removed } else { Vec::new() }
}

/// Every stored row, as `(action, combo)`, [unbound](KeyCombo::unbound) ones too.
pub fn load_all(reg: &Registry) -> Result<Vec<(String, KeyCombo)>, RegistryError> {
    let rows = crate::rows(reg, ROOT, |_, row, path| KeyCombo::from_record(&row, path))?;
    Ok(rows
        .into_iter()
        .map(|(name, combo)| {
            (
                icedtea_registry::path::decode_segment(&name).to_string(),
                combo,
            )
        })
        .collect())
}

pub fn set(reg: &Registry, action: &str, combo: &KeyCombo) -> Result<u64, RegistryError> {
    reg.set(&path_for(action), &Value::Record(combo.record()))
}

pub fn remove(reg: &Registry, action: &str) -> Result<u64, RegistryError> {
    reg.unset(&path_for(action))
}

/// The default bindings, mirroring `icedtea-config`'s `default_config`. Used by
/// the importer when the old config had no keybindings table at all.
pub fn default_bindings() -> Vec<(String, KeyCombo)> {
    let mut out = Vec::new();
    let mut add = |action: &str, mods: &[&str], key: &str| {
        out.push((
            action.to_string(),
            KeyCombo {
                modifiers: mods.iter().map(|m| (*m).to_string()).collect(),
                key: key.to_string(),
            },
        ));
    };
    add("close", &["SUPER"], "KEY_q");
    // For a modifier key alone, that is once it is released with nothing else in between.
    add(START_MENU, &[], "KEY_Super_L");
    add(TRAY, &["SUPER"], "KEY_b");
    add("fullscreen", &["SUPER"], "KEY_f");
    add("reload", &["SUPER", "SHIFT"], "KEY_r");
    add("quit", &["SUPER", "SHIFT"], "KEY_q");
    add("cycle:alt_tab", &["SUPER"], "KEY_Tab");
    add("spawn:terminal", &["SUPER"], "KEY_Return");
    add("snap:left", &["SUPER"], "KEY_Left");
    add("snap:right", &["SUPER"], "KEY_Right");
    add("snap:up", &["SUPER"], "KEY_Up");
    add("snap:down", &["SUPER"], "KEY_Down");
    add("snap:restore", &["SUPER", "SHIFT"], "KEY_Left");
    for n in 1..=9u32 {
        add(&format!("workspace:{n}"), &["SUPER"], &format!("KEY_{n}"));
        add(
            &format!("move_to_workspace:{n}"),
            &["SUPER", "CTRL"],
            &format!("KEY_{n}"),
        );
    }
    for (action, key) in POWER_KEY_BINDINGS {
        add(action, &[], key);
    }
    out
}

/// [`default_bindings`] as of before there were rows for removed shortcuts.
pub fn early_default_bindings() -> Vec<(String, KeyCombo)> {
    let mut bindings = default_bindings();
    bindings.retain(|(action, _)| !LATER.contains(&action.as_str()));
    bindings
}

/// Dynamic domains are unregistered, so `specs()` is empty — present for a
/// uniform domain interface.
pub fn specs() -> Vec<KeySpec> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Mutation checks: go by the spelling of the key, or the order or count of the modifiers; do
    // not look at one side's modifiers; have all names that no key has be the same.
    #[test]
    fn a_combo_is_the_same_however_it_is_written() {
        let combo = |modifiers: &[&str], key: &str| KeyCombo {
            modifiers: modifiers.iter().map(ToString::to_string).collect(),
            key: key.to_string(),
        };
        let cases = [
            (combo(&[], "XF86_PowerOff"), "KEY_XF86PowerOff", true),
            (combo(&[], "XF86_PowerOff"), "KEY_XF86Sleep", false),
            (combo(&[], "KEY_RETURN"), "KEY_Return", true),
            (combo(&["SUPER"], "KEY_q"), "KEY_q", false),
            (combo(&[], "KEY_nokey"), "KEY_nokey", true),
            (combo(&[], "KEY_nokey"), "KEY_no_other", false),
            (combo(&[], ""), "KEY_nokey", false),
        ];
        for (one, key, is_same) in cases {
            let other = combo(&[], key);
            assert_eq!(one.is_same_as(&other), is_same, "{one:?}, {other:?}");
            assert_eq!(other.is_same_as(&one), is_same, "{other:?}, {one:?}");
        }
        let one = combo(&["SUPER", "SHIFT", "SUPER"], "KEY_q");
        assert!(one.is_same_as(&combo(&["SHIFT", "SUPER"], "KEY_q")));
    }

    #[test]
    fn combo_round_trips_through_a_record() {
        let combo = KeyCombo {
            modifiers: vec!["SUPER".into(), "SHIFT".into()],
            key: "KEY_q".into(),
        };
        let back = KeyCombo::from_record(&combo.record(), "/x").unwrap();
        assert_eq!(back, combo);
    }

    /// One binding set by itself leaves the other defaults on, and one that was
    /// removed stays off, whoever saved it.
    // Mutation check: take the defaults only while nothing is stored, or leave out the
    // row of a removed one.
    #[test]
    fn a_single_stored_binding_leaves_the_other_defaults() {
        let store = icedtea_registry::Store::in_memory(crate::schema()).unwrap();
        let reg = Registry::direct(std::sync::Arc::new(std::sync::Mutex::new(store)));
        let mut expected: HashMap<_, _> = default_bindings().into_iter().collect();
        assert_eq!(load(&reg).unwrap(), expected);

        let combo = KeyCombo {
            modifiers: vec!["SUPER".into()],
            key: "KEY_F7".into(),
        };
        for action in ["spawn:foot", "close"] {
            set(&reg, action, &combo).unwrap();
            expected.insert(action.into(), combo.clone());
            assert_eq!(load(&reg).unwrap(), expected);
        }

        let opened = crate::Config::load(&reg).unwrap();
        let mut config = opened.clone();
        config.keybindings.remove("reload").unwrap();
        config.keybindings.remove("spawn:foot").unwrap();
        config.save_changes(&[&opened], &reg).unwrap();
        expected.remove("reload").unwrap();
        expected.remove("spawn:foot").unwrap();
        assert_eq!(load(&reg).unwrap(), expected);
        assert_eq!(load_all(&reg).unwrap().len(), 2, "close, and reload is off");
        config.save(&reg).unwrap();
        assert_eq!(load(&reg).unwrap(), expected);

        // Unset is the default again, as for any setting.
        remove(&reg, "reload").unwrap();
        assert!(load(&reg).unwrap().contains_key("reload"));
    }

    /// Mutation check: count every default that is missing as removed, or none; count one that
    /// there was not yet.
    #[test]
    fn what_an_earlier_version_stored_tells_removed_from_never_stored() {
        let all: Vec<String> = early_default_bindings()
            .iter()
            .map(|(a, _)| path_for(a))
            .collect();
        let but = |gone: &[&str]| -> Vec<String> {
            let gone: Vec<String> = gone.iter().map(|a| path_for(a)).collect();
            all.iter().filter(|p| !gone.contains(p)).cloned().collect()
        };
        let paths = |rows: Vec<(String, Value)>| -> Vec<String> {
            rows.into_iter().map(|(path, _)| path).collect()
        };
        assert!(removed_before_unbound(&all).is_empty());
        assert_eq!(
            paths(removed_before_unbound(&but(&["close", "reload"]))),
            [path_for("close"), path_for("reload")]
        );
        let mut along = crate::appearance::specs();
        along.extend(crate::behavior::specs());
        let along: Vec<String> = along.iter().map(|spec| spec.path.to_string()).collect();
        for few in [&all[..0], &all[..1], &all[..5], &[path_for("spawn:foot")]] {
            let with = |others: &[String]| paths(removed_before_unbound(&[few, others].concat()));
            assert!(with(&[]).is_empty(), "{few:?}");
            assert!(with(&along[..3]).is_empty(), "{few:?}, and a few settings");
            // One that is new since is not stored.
            let gone = if few.is_empty() {
                Vec::new()
            } else {
                all.iter().filter(|p| !few.contains(p)).cloned().collect()
            };
            assert_eq!(with(&along[1..]), gone, "{few:?}, and all settings");
        }
    }

    /// An empty key unbinds; none at all is a damaged row, which binds nothing.
    // Mutation check: take a missing key for an empty one.
    #[test]
    fn a_row_without_a_key_is_damaged_and_not_unbound() {
        let store = icedtea_registry::Store::in_memory(crate::schema()).unwrap();
        let reg = Registry::direct(std::sync::Arc::new(std::sync::Mutex::new(store)));
        set(&reg, "reload", &KeyCombo::unbound()).unwrap();
        let mut row = KeyCombo::unbound().record();
        row.remove("key");
        reg.set(&path_for("close"), &Value::Record(row)).unwrap();
        assert_eq!(crate::damaged(&reg).unwrap(), [path_for("close")]);
        let bound = load(&reg).unwrap();
        assert!(!bound.contains_key("close") && !bound.contains_key("reload"));
        assert_eq!(load_all(&reg).unwrap().len(), 1);
    }

    #[test]
    fn default_bindings_include_the_power_keys() {
        let bindings = default_bindings();
        for (action, key) in POWER_KEY_BINDINGS {
            let combo = bindings
                .iter()
                .find(|(a, _)| a == action)
                .map(|(_, c)| c)
                .unwrap_or_else(|| panic!("missing {action}"));
            assert!(combo.modifiers.is_empty());
            assert_eq!(combo.key, key);
        }
    }
}
