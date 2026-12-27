//! What programs that are not ours look like, where the user has chosen that: their theme, icons,
//! pointer and font. Without a choice they have what they had, and nothing of it is touched.

use serde::{Deserialize, Serialize};

use icedtea_registry::{KeySpec, Registry, RegistryError, Tag, Value};

use crate::{as_opt_str, as_opt_u64, as_u64, fixed, spec_nullable, spec_range};

/// What all of these are under.
pub const ROOT: &str = "/org/icedtea/themes";
pub const GTK: &str = "/org/icedtea/themes/gtk";
pub const ICONS: &str = "/org/icedtea/themes/icons";
pub const CURSOR: &str = "/org/icedtea/themes/cursor";
pub const CURSOR_SIZE: &str = "/org/icedtea/themes/cursor_size";
pub const FONT: &str = "/org/icedtea/themes/font";
pub const FONT_SIZE: &str = "/org/icedtea/themes/font_size";

/// How large the pointer can be, in logical pixels.
pub const CURSOR_SIZES: std::ops::RangeInclusive<u32> = 16..=96;
/// How large it is without a choice: libXcursor's own size, and that of the compositor.
pub const DEFAULT_CURSOR_SIZE: u32 = 24;
/// How large the font can be, in points.
pub const FONT_SIZES: std::ops::RangeInclusive<u32> = 6..=32;
/// The size of a font that is chosen, until another is. It is that of GNOME's own.
pub const DEFAULT_FONT_SIZE: u32 = 11;

pub fn specs() -> Vec<KeySpec> {
    vec![
        spec_nullable(
            GTK,
            Tag::Str,
            "GTK theme by the name of its directory, or null for the one there is, \
             which is Adwaita if no other is set for GNOME. Adwaita, and one with a dark variant, \
             goes with the mode of the desktop.",
        ),
        spec_nullable(
            ICONS,
            Tag::Str,
            "Icon theme by the name of its directory, for the desktop and GTK programs, or null \
             for the one there is.",
        ),
        spec_nullable(
            CURSOR,
            Tag::Str,
            "Cursor theme by the name of its directory, or null for the one there is.",
        ),
        KeySpec {
            range: Some((
                Value::Uint((*CURSOR_SIZES.start()).into()),
                Value::Uint((*CURSOR_SIZES.end()).into()),
            )),
            ..spec_nullable(
                CURSOR_SIZE,
                Tag::Uint,
                "Size of the pointer in logical pixels, or null for the usual one.",
            )
        },
        spec_nullable(
            FONT,
            Tag::Str,
            "Font family for GTK programs, or null for the one there is.",
        ),
        spec_range(
            FONT_SIZE,
            Tag::Uint,
            Value::Uint(DEFAULT_FONT_SIZE.into()),
            "Size of the font in points, if one is chosen.",
            Value::Uint((*FONT_SIZES.start()).into()),
            Value::Uint((*FONT_SIZES.end()).into()),
        ),
    ]
}

/// The names are as they are stored: what is not installed, or is no name at all, is found out by
/// whoever looks for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Themes {
    pub gtk: Option<String>,
    pub icons: Option<String>,
    pub cursor: Option<String>,
    pub cursor_size: Option<u32>,
    pub font: Option<String>,
    pub font_size: u32,
}

impl Default for Themes {
    fn default() -> Self {
        Themes {
            gtk: None,
            icons: None,
            cursor: None,
            cursor_size: None,
            font: None,
            font_size: DEFAULT_FONT_SIZE,
        }
    }
}

impl Themes {
    pub fn load(reg: &Registry) -> Result<Themes, RegistryError> {
        let name = |path: &str| {
            let name = fixed(reg, path, as_opt_str)?;
            Ok::<_, RegistryError>(name.filter(|name| !name.is_empty()))
        };
        let size = u32::try_from(fixed(reg, FONT_SIZE, as_u64)?).unwrap_or(u32::MAX);
        let cursor_size = fixed(reg, CURSOR_SIZE, as_opt_u64)?.map(|size| {
            let size = u32::try_from(size).unwrap_or(u32::MAX);
            size.clamp(*CURSOR_SIZES.start(), *CURSOR_SIZES.end())
        });
        Ok(Themes {
            gtk: name(GTK)?,
            icons: name(ICONS)?,
            cursor: name(CURSOR)?,
            cursor_size,
            font: name(FONT)?,
            font_size: size.clamp(*FONT_SIZES.start(), *FONT_SIZES.end()),
        })
    }

    pub fn entries(&self) -> Vec<(String, Value)> {
        let name = |path: &str, name: &Option<String>| {
            let value = name.clone().map_or(Value::Null, Value::Str);
            (path.to_string(), value)
        };
        vec![
            name(GTK, &self.gtk),
            name(ICONS, &self.icons),
            name(CURSOR, &self.cursor),
            (
                CURSOR_SIZE.to_string(),
                self.cursor_size
                    .map_or(Value::Null, |size| Value::Uint(size.into())),
            ),
            name(FONT, &self.font),
            (FONT_SIZE.to_string(), Value::Uint(self.font_size.into())),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What is stored is what is loaded, every key has an entry, and a store that knows none of
    /// them has no choice in it.
    // Mutation checks: leave an entry out; give two of them the same key; load an empty name.
    #[test]
    fn a_choice_is_kept_and_nothing_is_the_default() {
        let store = icedtea_registry::Store::in_memory(crate::schema()).expect("a store");
        let reg = Registry::direct(std::sync::Arc::new(std::sync::Mutex::new(store)));
        assert_eq!(Themes::load(&reg).expect("load"), Themes::default());
        let chosen = Themes {
            gtk: Some("Arc".into()),
            icons: Some("Papirus".into()),
            cursor: Some("Bibata".into()),
            cursor_size: Some(48),
            font: Some("Inter".into()),
            font_size: 13,
        };
        crate::write(&reg, &[], chosen.entries()).expect("saved");
        assert_eq!(Themes::load(&reg).expect("load"), chosen);
        let mut declared: Vec<_> = specs().iter().map(|spec| spec.path.to_string()).collect();
        let mut written: Vec<_> = chosen.entries().into_iter().map(|(path, _)| path).collect();
        declared.sort();
        written.sort();
        assert_eq!(written, declared);
        reg.set(GTK, &Value::Str(String::new())).expect("set");
        assert_eq!(Themes::load(&reg).expect("load").gtk, None);
        assert!(reg.set(FONT_SIZE, &Value::Uint(200)).is_err());
        assert!(reg.set(CURSOR_SIZE, &Value::Uint(4000)).is_err());
        reg.set(CURSOR_SIZE, &Value::Null).expect("no choice");
    }
}
