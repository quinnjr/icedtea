//! The wallpapers that come with the desktop. Each is a pair of pictures, one for each mode.
//!
//! They are installed as `icedtea/wallpapers/waves-dark.png` and so on, in any of the folders that
//! programs look for their data in (`XDG_DATA_HOME`, `XDG_DATA_DIRS`).

use std::ffi::OsString;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::theme::ColorScheme;

/// Where a package or an administrator puts data, whatever `XDG_DATA_DIRS` says.
const USUAL_DIRS: &str = "/usr/local/share:/usr/share";

/// One of the wallpapers of our own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WallpaperSet {
    #[default]
    Waves,
    IceCubes,
    Ripples,
}

impl WallpaperSet {
    pub const ALL: [WallpaperSet; 3] = [
        WallpaperSet::Waves,
        WallpaperSet::IceCubes,
        WallpaperSet::Ripples,
    ];

    /// As it is in the registry, and what the names of its files begin with.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            WallpaperSet::Waves => "waves",
            WallpaperSet::IceCubes => "ice-cubes",
            WallpaperSet::Ripples => "ripples",
        }
    }

    #[must_use]
    pub fn from_name(name: &str) -> Option<WallpaperSet> {
        WallpaperSet::ALL.into_iter().find(|it| it.name() == name)
    }

    /// Its picture for `scheme`, if it is installed.
    #[must_use]
    pub fn picture(self, scheme: ColorScheme) -> Option<String> {
        self.picture_in(&data_dirs(|name| std::env::var_os(name)), scheme)
    }

    fn picture_in(self, dirs: &[PathBuf], scheme: ColorScheme) -> Option<String> {
        let name = format!("{}-{}.png", self.name(), scheme.name());
        let paths = dirs
            .iter()
            .map(|dir| dir.join("icedtea/wallpapers").join(&name));
        let path = paths.into_iter().find(|path| path.is_file())?;
        path.into_os_string().into_string().ok()
    }
}

/// Where data is looked for, the first place first.
fn data_dirs(env: impl Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
    let set = |name: &str| env(name).filter(|value| !value.is_empty());
    let home = set("XDG_DATA_HOME").map(PathBuf::from);
    let home = home.or_else(|| Some(PathBuf::from(set("HOME")?).join(".local/share")));
    let shared = set("XDG_DATA_DIRS").unwrap_or_default();
    let mut dirs: Vec<PathBuf> = home.into_iter().collect();
    dirs.extend(std::env::split_paths(&shared));
    dirs.extend(std::env::split_paths(USUAL_DIRS));
    // One that is not absolute is to be left out.
    dirs.retain(|dir| dir.is_absolute());
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The user's own folder is before the shared ones, and the usual ones are there in any case.
    // Mutation checks: leave out the home, or the usual ones; keep what is not absolute; take an
    // empty value for one.
    #[test]
    fn data_is_looked_for_where_the_environment_says() {
        let dirs = |vars: &[(&str, &str)]| {
            let env = |name: &str| {
                let is = vars.iter().find(|(var, _)| *var == name);
                is.map(|(_, value)| OsString::from(value))
            };
            let dirs = data_dirs(env).into_iter();
            dirs.map(|dir| dir.display().to_string())
                .collect::<Vec<_>>()
        };
        let usual = ["/usr/local/share", "/usr/share"];
        assert_eq!(dirs(&[]), usual);
        assert_eq!(
            dirs(&[("HOME", "/h"), ("XDG_DATA_HOME", "")]),
            ["/h/.local/share", usual[0], usual[1]]
        );
        let all = [
            ("HOME", "/h"),
            ("XDG_DATA_HOME", "/d"),
            ("XDG_DATA_DIRS", "/a:b:/c"),
        ];
        assert_eq!(dirs(&all), ["/d", "/a", "/c", usual[0], usual[1]]);
    }

    /// The first folder that has the picture counts, and each mode has one of its own.
    // Mutation checks: take the last one; take a folder for a file; leave out the mode.
    #[test]
    fn a_set_has_a_picture_for_each_mode_where_it_is_installed() {
        let root = tempfile::tempdir().expect("a folder");
        let [first, second] = ["first", "second"].map(|name| root.path().join(name));
        for dir in [&first, &second] {
            std::fs::create_dir_all(dir.join("icedtea/wallpapers")).expect("made");
        }
        let set = WallpaperSet::IceCubes;
        let dirs = [first.clone(), second.clone()];
        let of = |scheme| set.picture_in(&dirs, scheme);
        let at = |dir: &PathBuf, mode: &str| {
            let name = format!("icedtea/wallpapers/ice-cubes-{mode}.png");
            dir.join(name).display().to_string()
        };
        assert_eq!(of(ColorScheme::Dark), None);
        std::fs::write(at(&second, "dark"), "").expect("written");
        std::fs::create_dir(at(&first, "dark")).expect("made");
        assert_eq!(of(ColorScheme::Dark), Some(at(&second, "dark")));
        assert_eq!(of(ColorScheme::Light), None);
        for dir in [&first, &second] {
            std::fs::write(at(dir, "light"), "").expect("written");
        }
        assert_eq!(of(ColorScheme::Light), Some(at(&first, "light")));
    }

    /// The pictures that are in the repository are those that are looked for.
    // Mutation check: give a set another name.
    #[test]
    fn each_set_is_there_to_be_installed() {
        let assets = concat!(env!("CARGO_MANIFEST_DIR"), "/../session/assets/wallpapers/");
        for set in WallpaperSet::ALL {
            assert_eq!(WallpaperSet::from_name(set.name()), Some(set));
            let stored = serde_json::to_value(set).expect("it can be written");
            assert_eq!(stored, set.name());
            for scheme in ColorScheme::ALL {
                let path = format!("{assets}{}-{}.png", set.name(), scheme.name());
                let picture = std::fs::read(&path).unwrap_or_else(|err| panic!("{path}: {err}"));
                // How large it is stands right after what every PNG begins with.
                let side = |at: usize| u32::from_be_bytes(picture[at..at + 4].try_into().unwrap());
                assert_eq!((side(16), side(20)), (3840, 2160), "{path}");
            }
        }
        assert_eq!(WallpaperSet::from_name("glaciers"), None);
    }
}
