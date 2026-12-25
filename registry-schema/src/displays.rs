//! Displays — a **dynamic** domain: one key per output holding a `Record` of
//! that output's fields (`/org/icedtea/displays/<output>`), because the set of
//! outputs is only known at runtime and hot-unplug adds/removes keys. One key
//! per output (rather than `/<output>/<field>` leaves) keeps
//! `List(ROOT, false)` able to see every output directly. Unregistered, so it
//! rides the open fallback with typed helpers.

use serde::{Deserialize, Serialize};

use icedtea_registry::{KeySpec, Registry, RegistryError, Tag, Value};

use crate::{as_bool, as_u64};

pub const ROOT: &str = "/org/icedtea/displays";

pub fn output_root(name: &str) -> String {
    format!("{ROOT}/{name}")
}

/// Mirror of the old `contract::DisplayConfig`, with conversions to/from the
/// wire type at the compositor's `apply_display_config` / upsert seam.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayConfig {
    pub name: String,
    pub enabled: bool,
    pub width: i32,
    pub height: i32,
    pub refresh_mhz: i32,
    /// Where it is to the others, if that is known: a program may have saved only its scale.
    pub place: Option<(i32, i32)>,
    pub scale: f64,
    pub transform: i32,
}

impl From<icedtea_contract::DisplayConfig> for DisplayConfig {
    fn from(d: icedtea_contract::DisplayConfig) -> Self {
        DisplayConfig {
            name: d.name,
            enabled: d.enabled,
            width: d.width,
            height: d.height,
            refresh_mhz: d.refresh_mhz,
            place: Some((d.x, d.y)),
            scale: d.scale,
            transform: d.transform,
        }
    }
}

impl From<DisplayConfig> for icedtea_contract::DisplayConfig {
    fn from(d: DisplayConfig) -> Self {
        let (x, y) = d.place.unwrap_or_default();
        icedtea_contract::DisplayConfig {
            name: d.name,
            enabled: d.enabled,
            width: d.width,
            height: d.height,
            refresh_mhz: d.refresh_mhz,
            x,
            y,
            scale: d.scale,
            transform: d.transform,
        }
    }
}

fn record_of(display: &DisplayConfig) -> Value {
    let mut row = std::collections::BTreeMap::new();
    row.insert("enabled".to_string(), Value::Bool(display.enabled));
    row.insert("width".to_string(), Value::Int(display.width as i64));
    row.insert("height".to_string(), Value::Int(display.height as i64));
    row.insert(
        "refresh_mhz".to_string(),
        Value::Int(display.refresh_mhz as i64),
    );
    if let Some((x, y)) = display.place {
        row.insert("x".to_string(), Value::Int(x as i64));
        row.insert("y".to_string(), Value::Int(y as i64));
    }
    row.insert("scale".to_string(), Value::Double(display.scale));
    row.insert(
        "transform".to_string(),
        Value::Uint(display.transform.max(0) as u64),
    );
    Value::Record(row)
}

impl DisplayConfig {
    pub fn entries(&self) -> Vec<(String, Value)> {
        vec![(output_root(&self.name), record_of(self))]
    }

    pub(crate) fn from_record(
        name: &str,
        row: std::collections::BTreeMap<String, Value>,
    ) -> Result<Self, RegistryError> {
        let path = output_root(name);
        let int = |field: &str| -> Result<i32, RegistryError> {
            match row.get(field).cloned() {
                Some(Value::Int(n)) => Ok(n as i32),
                Some(Value::Uint(n)) => Ok(n as i32),
                Some(other) => Err(RegistryError::TypeMismatch {
                    path: path.clone(),
                    expected: Tag::Int,
                    got: other.tag(),
                }),
                None => Ok(0),
            }
        };
        let enabled = row
            .get("enabled")
            .cloned()
            .map(|v| as_bool(v, &path))
            .transpose()?
            .unwrap_or(true);
        let scale = match row.get("scale").cloned() {
            Some(Value::Double(s)) => s,
            Some(other) => {
                return Err(RegistryError::TypeMismatch {
                    path: path.clone(),
                    expected: Tag::Double,
                    got: other.tag(),
                });
            }
            None => 1.0,
        };
        let transform = row
            .get("transform")
            .cloned()
            .map(|v| as_u64(v, &path))
            .transpose()?
            .unwrap_or(0) as i32;
        let (x, y) = (int("x")?, int("y")?);
        let is_placed = row.contains_key("x") && row.contains_key("y");
        Ok(DisplayConfig {
            name: name.to_string(),
            enabled,
            width: int("width")?,
            height: int("height")?,
            refresh_mhz: int("refresh_mhz")?,
            place: is_placed.then_some((x, y)),
            scale,
            transform,
        })
    }

    pub fn load_all(reg: &Registry) -> Result<Vec<DisplayConfig>, RegistryError> {
        let rows = crate::rows(reg, ROOT, |name, row, _| {
            DisplayConfig::from_record(name, row)
        })?;
        Ok(rows.into_iter().map(|(_, display)| display).collect())
    }

    /// Persist these displays. Others that are saved stay: one that is not connected
    /// now may be again.
    pub fn save_all(
        reg: &Registry,
        displays: &[DisplayConfig],
    ) -> Result<Vec<String>, RegistryError> {
        let entries: Vec<(String, Value)> = displays.iter().flat_map(|d| d.entries()).collect();
        crate::write(reg, &[], entries)
    }
}

/// Dynamic domain — no static specs.
pub fn specs() -> Vec<KeySpec> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_save_leaves_the_displays_that_it_does_not_name() {
        let store = icedtea_registry::Store::in_memory(crate::schema()).unwrap();
        let reg = Registry::direct(std::sync::Arc::new(std::sync::Mutex::new(store)));
        let display = |name: &str, scale| DisplayConfig {
            name: name.to_string(),
            enabled: true,
            width: 1920,
            height: 1080,
            refresh_mhz: 60_000,
            place: Some((0, 0)),
            scale,
            transform: 0,
        };
        let (docked, panel) = (display("DP-1", 1.0), display("eDP-1", 1.0));
        DisplayConfig::save_all(&reg, &[docked.clone(), panel]).unwrap();
        let panel = display("eDP-1", 2.0);
        DisplayConfig::save_all(&reg, std::slice::from_ref(&panel)).unwrap();
        assert_eq!(DisplayConfig::load_all(&reg).unwrap(), [docked, panel]);
    }

    /// A row that says nothing of a place is not at 0,0, and is not stored as if it was.
    // Mutation checks: read it as 0,0; store that; take one of the two for a place.
    #[test]
    fn a_row_without_a_place_has_none() {
        let scale = ("scale", Value::Double(2.0));
        let (x, y) = (("x", Value::Int(0)), ("y", Value::Int(0)));
        for (fields, place) in [
            (vec![scale.clone()], None),
            (vec![scale.clone(), x.clone()], None),
            (vec![scale, x, y], Some((0, 0))),
        ] {
            let row = fields.into_iter().map(|(name, value)| (name.into(), value));
            let read = DisplayConfig::from_record("DP-1", row.collect()).unwrap();
            assert_eq!((read.scale, read.place), (2.0, place));
            let Value::Record(row) = record_of(&read) else {
                panic!("a record");
            };
            assert_eq!(DisplayConfig::from_record("DP-1", row).unwrap(), read);
        }
    }
}
