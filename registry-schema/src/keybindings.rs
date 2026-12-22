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

use crate::{as_str, as_str_list};

pub const ROOT: &str = "/org/icedtea/keybindings";

/// The A3 power-key bindings that a pre-A3 config must be backfilled with.
/// Kept here (not in `icedtea-config`, which is going away) so the migration
/// and the tests share one source.
pub const POWER_KEY_BINDINGS: [(&str, &str); 3] = [
    ("spawn:icedtea-session lock", "XF86_PowerOff"),
    ("spawn:icedtea-session suspend", "XF86_Sleep"),
    ("spawn:icedtea-session hibernate", "XF86_Hibernate"),
];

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
        let key = row
            .get("key")
            .cloned()
            .map(|v| as_str(v, path))
            .transpose()?
            .unwrap_or_default();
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

/// The rows to add to `stored`, the paths there are under [`ROOT`] in a registry
/// from before [`KeyCombo::unbound`].
///
/// The defaults counted only while nothing was stored. Settings, and the import,
/// therefore stored all the bindings there were, so a default that is missing
/// from those had been removed. But a few that were set one by one, with
/// `registry set`, say nothing of the others, whose defaults were lost only by
/// mistake. So it takes at least half of the defaults to be stored.
#[must_use]
pub fn removed_before_unbound(stored: &[String]) -> Vec<(String, Value)> {
    let removed = unbound_defaults(stored);
    if removed.len() * 2 > default_bindings().len() {
        return Vec::new();
    }
    removed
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

/// Dynamic domains are unregistered, so `specs()` is empty — present for a
/// uniform domain interface.
pub fn specs() -> Vec<KeySpec> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// Mutation check: count every default that is missing as removed, or none.
    #[test]
    fn what_an_earlier_version_stored_tells_removed_from_never_stored() {
        let all: Vec<String> = default_bindings()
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
        for few in [&all[..0], &all[..1], &all[..5], &[path_for("spawn:foot")]] {
            assert!(removed_before_unbound(few).is_empty(), "{few:?}");
        }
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
