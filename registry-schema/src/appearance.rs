//! Appearance settings — the registry home of the old `config.appearance`.

use std::ops::RangeInclusive;

use serde::{Deserialize, Serialize};

use icedtea_registry::{KeySpec, Registry, RegistryError, Tag, Value};

use crate::theme::{ColorScheme, FOLLOWS_MODE};
use crate::wallpaper::WallpaperSet;
use crate::{
    as_opt_str, as_opt_u64, as_str, as_u64, fixed, spec, spec_choices, spec_nullable, spec_range,
};

/// What all of these are under.
pub const ROOT: &str = "/org/icedtea/appearance";
/// `light` or `dark`: see [`crate::theme`].
pub const COLOR_SCHEME: &str = "/org/icedtea/appearance/color_scheme";
pub const BAR_POSITION: &str = "/org/icedtea/appearance/bar_position";
pub const BAR_HEIGHT: &str = "/org/icedtea/appearance/taskbar_height";
/// Where it was stored while the bar did not go by it. See [`chosen_before`].
pub const OLD_BAR_HEIGHT: &str = "/org/icedtea/appearance/bar_height";
pub const CORNER_RADIUS: &str = "/org/icedtea/appearance/corner_radius";
pub const SNAP_GAP: &str = "/org/icedtea/appearance/snap_gap";
pub const PALETTE_BACKGROUND: &str = "/org/icedtea/appearance/palette/background";
pub const PALETTE_FOREGROUND: &str = "/org/icedtea/appearance/palette/foreground";
pub const PALETTE_ACCENT: &str = "/org/icedtea/appearance/palette/accent";
pub const WALLPAPER: &str = "/org/icedtea/appearance/wallpaper";

/// Which of the wallpapers of our own there is while [`WALLPAPER`] is null. It has a key of its own,
/// as a program from before there were any takes that one for a path.
pub const WALLPAPER_SET: &str = "/org/icedtea/appearance/wallpaper_set";

/// The one picture that came with the desktop until there were sets. It is not installed any more.
const OLD_WALLPAPER: &str = "/usr/share/icedtea/default-wallpaper.png";

/// How high the taskbar can be. Its buttons need the least, and it has that until another is
/// chosen.
pub const BAR_HEIGHTS: RangeInclusive<i32> = 28..=96;

/// What was stored of the height for everyone, with a bar that was as high as it is now.
const OLD_DEFAULT_HEIGHT: u64 = 42;

/// The height that a store from before the bar went by it asks for: none if it is what everyone
/// had there. There is a new key as 42 can be chosen by now.
#[must_use]
pub fn chosen_before(height: u64) -> Option<i32> {
    (height != OLD_DEFAULT_HEIGHT).then(|| to_bar_height(height))
}

fn to_bar_height(stored: u64) -> i32 {
    let height = i32::try_from(stored).unwrap_or(i32::MAX);
    height.clamp(*BAR_HEIGHTS.start(), *BAR_HEIGHTS.end())
}

pub fn specs() -> Vec<KeySpec> {
    vec![
        spec_choices(
            COLOR_SCHEME,
            Tag::Str,
            Value::Str(ColorScheme::default().name().into()),
            "Whether the desktop is light or dark.",
            ColorScheme::ALL
                .map(|it| Value::Str(it.name().into()))
                .to_vec(),
        ),
        spec_choices(
            BAR_POSITION,
            Tag::Str,
            Value::Str("bottom".into()),
            "Which screen edge the bar is anchored to.",
            vec![Value::Str("top".into()), Value::Str("bottom".into())],
        ),
        spec_range(
            OLD_BAR_HEIGHT,
            Tag::Uint,
            Value::Uint(OLD_DEFAULT_HEIGHT),
            "What taskbar_height is while that is null, but for 42, which nobody chose.",
            Value::Uint(1),
            Value::Uint(4096),
        ),
        KeySpec {
            range: Some((
                Value::Uint(BAR_HEIGHTS.start().unsigned_abs().into()),
                Value::Uint(BAR_HEIGHTS.end().unsigned_abs().into()),
            )),
            ..spec_nullable(
                BAR_HEIGHT,
                Tag::Uint,
                "Height of the taskbar in logical pixels, or null for the usual one.",
            )
        },
        spec_range(
            CORNER_RADIUS,
            Tag::Uint,
            Value::Uint(8),
            "Window corner radius in logical pixels.",
            Value::Uint(0),
            Value::Uint(256),
        ),
        spec_range(
            SNAP_GAP,
            Tag::Uint,
            Value::Uint(8),
            "Gap left between snapped windows and the screen edge.",
            Value::Uint(0),
            Value::Uint(256),
        ),
        spec(
            PALETTE_BACKGROUND,
            Tag::Str,
            Value::Str(FOLLOWS_MODE.into()),
            "Colour behind the title of a window: #rrggbb, or auto for that of the mode.",
        ),
        spec(
            PALETTE_FOREGROUND,
            Tag::Str,
            Value::Str(FOLLOWS_MODE.into()),
            "Colour of the title of a window: #rrggbb, or auto for that of the mode.",
        ),
        spec(
            PALETTE_ACCENT,
            Tag::Str,
            Value::Str(FOLLOWS_MODE.into()),
            "Colour of what is chosen, focused or active: #rrggbb, or auto for that of the mode.",
        ),
        spec_nullable(
            WALLPAPER,
            Tag::Str,
            "Path of a picture to have for a wallpaper, or null for what wallpaper_set says.",
        ),
        spec_choices(
            WALLPAPER_SET,
            Tag::Str,
            Value::Str(WallpaperSet::default().name().into()),
            "The wallpaper that comes with the desktop and follows its mode.",
            WallpaperSet::ALL
                .map(|it| Value::Str(it.name().into()))
                .to_vec(),
        ),
    ]
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Palette {
    pub background: String,
    pub foreground: String,
    pub accent: String,
}

/// Mirror of the old `contract::Appearance`, field-for-field, so the importer
/// can deserialize a pre-registry row and the typed load/save round-trips it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Appearance {
    /// A row from before the registry has none.
    #[serde(default)]
    pub color_scheme: ColorScheme,
    pub bar_position: String,
    pub bar_height: i32,
    pub corner_radius: i32,
    pub snap_gap: i32,
    pub palette: Palette,
    /// The path of a picture of the user's own.
    pub wallpaper: Option<String>,
    /// What there is without one. A row from before the registry has none.
    #[serde(default)]
    pub wallpaper_set: WallpaperSet,
}

/// The D-Bus wire type (`icedtea_contract::Appearance`), which the compositor emits
/// in `Event::ConfigReloaded`. That tells the colours that are shown and not the
/// mode, which whoever wants it reads from the registry.
impl From<Appearance> for icedtea_contract::Appearance {
    fn from(a: Appearance) -> Self {
        icedtea_contract::Appearance {
            bar_position: a.bar_position,
            bar_height: a.bar_height,
            corner_radius: a.corner_radius,
            snap_gap: a.snap_gap,
            palette: icedtea_contract::Palette {
                background: a.palette.background,
                foreground: a.palette.foreground,
                accent: a.palette.accent,
            },
            wallpaper: a.wallpaper,
        }
    }
}

impl Appearance {
    pub fn load(reg: &Registry) -> Result<Appearance, RegistryError> {
        Ok(Appearance {
            color_scheme: fixed(reg, COLOR_SCHEME, |value, path| {
                // One that is none of the choices was stored by something else.
                let name = as_str(value, path)?;
                Ok(ColorScheme::from_name(&name).unwrap_or_default())
            })?,
            bar_position: fixed(reg, BAR_POSITION, as_str)?,
            bar_height: match fixed(reg, BAR_HEIGHT, as_opt_u64)? {
                Some(height) => to_bar_height(height),
                None => {
                    let before = chosen_before(fixed(reg, OLD_BAR_HEIGHT, as_u64)?);
                    before.unwrap_or(*BAR_HEIGHTS.start())
                }
            },
            corner_radius: fixed(reg, CORNER_RADIUS, as_u64)? as i32,
            snap_gap: fixed(reg, SNAP_GAP, as_u64)? as i32,
            palette: Palette {
                background: fixed(reg, PALETTE_BACKGROUND, as_str)?,
                foreground: fixed(reg, PALETTE_FOREGROUND, as_str)?,
                accent: fixed(reg, PALETTE_ACCENT, as_str)?,
            },
            wallpaper: fixed(reg, WALLPAPER, as_opt_str)?.filter(|path| path != OLD_WALLPAPER),
            wallpaper_set: fixed(reg, WALLPAPER_SET, |value, path| {
                // A newer program may have more of them.
                let name = as_str(value, path)?;
                Ok(WallpaperSet::from_name(&name).unwrap_or_default())
            })?,
        })
    }

    pub fn entries(&self) -> Vec<(String, Value)> {
        vec![
            (
                COLOR_SCHEME.to_string(),
                Value::Str(self.color_scheme.name().into()),
            ),
            (
                BAR_POSITION.to_string(),
                Value::Str(self.bar_position.clone()),
            ),
            (
                BAR_HEIGHT.to_string(),
                Value::Uint(self.bar_height.max(0) as u64),
            ),
            (
                CORNER_RADIUS.to_string(),
                Value::Uint(self.corner_radius.max(0) as u64),
            ),
            (
                SNAP_GAP.to_string(),
                Value::Uint(self.snap_gap.max(0) as u64),
            ),
            (
                PALETTE_BACKGROUND.to_string(),
                Value::Str(self.palette.background.clone()),
            ),
            (
                PALETTE_FOREGROUND.to_string(),
                Value::Str(self.palette.foreground.clone()),
            ),
            (
                PALETTE_ACCENT.to_string(),
                Value::Str(self.palette.accent.clone()),
            ),
            (
                WALLPAPER.to_string(),
                match &self.wallpaper {
                    Some(path) => Value::Str(path.clone()),
                    None => Value::Null,
                },
            ),
            (
                WALLPAPER_SET.to_string(),
                Value::Str(self.wallpaper_set.name().into()),
            ),
        ]
    }

    /// The picture that the desktop has: the user's own, or that of the set for the mode. Without
    /// either it has one plain colour.
    #[must_use]
    pub fn shown_wallpaper(&self) -> Option<String> {
        let own = self.wallpaper.clone();
        own.or_else(|| self.wallpaper_set.picture(self.color_scheme))
    }

    /// These, with the colours that title bars have in their mode.
    #[must_use]
    pub fn with_palette_shown(mut self) -> Appearance {
        self.palette = self.palette.shown(self.color_scheme);
        self
    }

    pub fn save(&self, reg: &Registry) -> Result<Vec<String>, RegistryError> {
        crate::write(reg, &[], self.entries())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_cover_every_declared_key() {
        let appearance = Appearance {
            color_scheme: ColorScheme::Light,
            bar_position: "top".into(),
            bar_height: 30,
            corner_radius: 4,
            snap_gap: 6,
            palette: Palette {
                background: "#000".into(),
                foreground: "#fff".into(),
                accent: "#f00".into(),
            },
            wallpaper: None,
            wallpaper_set: WallpaperSet::Ripples,
        };
        let paths: Vec<_> = appearance.entries().into_iter().map(|(p, _)| p).collect();
        let mut declared: Vec<_> = specs().into_iter().map(|s| s.path.to_string()).collect();
        // It is only read.
        declared.retain(|path| path != OLD_BAR_HEIGHT);
        declared.sort();
        let mut paths = paths;
        paths.sort();
        assert_eq!(paths, declared);
    }

    /// Everyone has the old default in their store, for a bar that did not go by it, and theirs
    /// stays as it was. Whoever had chosen another height gets it, and 42 can be chosen now.
    // Mutation checks: take the old default for a choice; do not read the old key; do not keep the
    // height within what there can be.
    #[test]
    fn the_height_that_everyone_had_stored_is_nobodys_choice() {
        let store = icedtea_registry::Store::in_memory(crate::schema()).expect("a store");
        let store = std::sync::Arc::new(std::sync::Mutex::new(store));
        let reg = Registry::direct(store);
        let height = || Appearance::load(&reg).expect("load").bar_height;
        let set = |path: &str, height| reg.set(path, &Value::Uint(height)).expect("set");
        assert_eq!(height(), 28);
        for (old, now) in [(42, 28), (50, 50), (4000, 96), (1, 28)] {
            set(OLD_BAR_HEIGHT, old);
            assert_eq!(height(), now, "{old}");
        }
        set(BAR_HEIGHT, 42);
        assert_eq!(height(), 42);
        assert!(reg.set(BAR_HEIGHT, &Value::Uint(27)).is_err());
        assert!(reg.set(BAR_HEIGHT, &Value::Uint(97)).is_err());
    }

    /// Whoever had a picture of their own still has it. The one that came with the desktop is no
    /// such, even if it was chosen by its path.
    // Mutation checks: do not leave out the old one; have the set win; have another default.
    #[test]
    fn a_picture_of_the_users_own_stays_after_an_upgrade() {
        let store = icedtea_registry::Store::in_memory(crate::schema()).expect("a store");
        let store = std::sync::Arc::new(std::sync::Mutex::new(store));
        let reg = Registry::direct(store);
        let load = || Appearance::load(&reg).expect("load");
        assert_eq!(load().wallpaper_set, WallpaperSet::Waves);
        for (stored, is) in [("/mine.png", Some("/mine.png")), (OLD_WALLPAPER, None)] {
            reg.set(WALLPAPER, &Value::Str(stored.into())).expect("set");
            assert_eq!(load().wallpaper.as_deref(), is);
        }
        reg.set(WALLPAPER, &Value::Str("/mine.png".into()))
            .expect("set");
        reg.set(WALLPAPER_SET, &Value::Str("ripples".into()))
            .expect("set");
        assert_eq!(load().wallpaper_set, WallpaperSet::Ripples);
        assert_eq!(load().shown_wallpaper().as_deref(), Some("/mine.png"));
        assert!(
            reg.set(WALLPAPER_SET, &Value::Str("/a.png".into()))
                .is_err()
        );
    }

    /// A set that only a newer program has costs nothing else, and stays stored for that one when
    /// another setting is saved.
    // Mutation check: fail for a name that is not known.
    #[test]
    fn a_set_of_a_newer_program_is_the_default_here() {
        let specs = crate::first_party_schema().into_iter();
        let schema = specs.filter(|spec| spec.path != WALLPAPER_SET).collect();
        let schema = icedtea_registry::Schema::new(schema).expect("a schema");
        let store = icedtea_registry::Store::in_memory(schema).expect("a store");
        let store = std::sync::Arc::new(std::sync::Mutex::new(store));
        let reg = Registry::direct(store);
        let newer = Value::Str("glaciers".into());
        reg.set(WALLPAPER_SET, &newer).expect("set");
        reg.set(SNAP_GAP, &Value::Uint(3)).expect("set");
        let before = crate::Config::load(&reg).expect("load");
        assert_eq!(before.appearance.wallpaper_set, WallpaperSet::Waves);
        assert_eq!(before.appearance.snap_gap, 3);
        let mut now = before.clone();
        now.appearance.corner_radius = 1;
        now.save_changes(&[&before], &reg).expect("saved");
        assert_eq!(reg.get(WALLPAPER_SET).expect("get").0, newer);
    }
}
