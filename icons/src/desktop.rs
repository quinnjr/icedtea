//! Which icon stands for an app: from a window's `app_id` to the icon its
//! `.desktop` file names.
//!
//! One resolver for every process that shows app icons (the panel's window
//! buttons, the compositor's title bars, notification cards), so a window
//! looks the same everywhere. The order is what GNOME Shell and KDE do:
//!
//! 1. the entry whose desktop id is `app_id` (`org.gnome.Nautilus` →
//!    `org.gnome.Nautilus.desktop`), ASCII-case-insensitively;
//! 2. the entry whose `StartupWMClass` is `app_id`, for apps whose window
//!    class is not their desktop id;
//! 3. `app_id` itself, when the theme has an icon by that name (`foot`);
//! 4. [`GENERIC_APP_ICON`].
//!
//! An `Icon=` the theme lacks (or a file that is gone) counts as no match.
//!
//! Only the keys this needs are read (`Icon`, `StartupWMClass`, `Hidden`),
//! and every read is bounded: a hostile or huge file in a data dir costs a
//! skipped entry, never memory.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::theme::IconTheme;

/// The theme's generic application icon, the last resort.
pub const GENERIC_APP_ICON: &str = "application-x-executable";

/// The most bytes read from one `.desktop` file. Real entries are a few KiB,
/// even with every translation.
const MAX_ENTRY_BYTES: u64 = 256 * 1024;

/// The most `.desktop` files indexed across all dirs.
const MAX_ENTRIES: usize = 8192;

/// The size a name is probed at in step 3. Any size works: a theme that has
/// the name at one size has it at the nearest one too.
const PROBE_SIZE: u32 = 48;

/// What stands for an app.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AppIcon {
    /// A theme icon name, looked up through the [`IconTheme`].
    Named(String),
    /// An absolute path from an `Icon=` key, drawn as that file.
    Path(PathBuf),
}

/// The XDG application dirs, user first, as the launcher and compositor
/// search them: `$XDG_DATA_HOME/applications` (default
/// `~/.local/share/applications`), then each `$XDG_DATA_DIRS` entry's
/// `applications` (default `/usr/local/share:/usr/share`).
#[must_use]
pub fn default_app_dirs() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| home.map(|home| home.join(".local/share")));
    let data_dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".to_owned());
    data_home
        .into_iter()
        .chain(
            data_dirs
                .split(':')
                .map(PathBuf::from)
                .filter(|path| path.is_absolute()),
        )
        .map(|dir| dir.join("applications"))
        .collect()
}

/// The two keys an entry contributes.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    icon: Option<String>,
    wm_class: Option<String>,
}

/// `Icon` and `StartupWMClass` from a `.desktop` file's `[Desktop Entry]`
/// group, or `None` for a `Hidden=true` entry (a deleted one, per the spec).
fn parse(text: &str) -> Option<Entry> {
    let mut in_entry = false;
    let mut entry = Entry {
        icon: None,
        wm_class: None,
    };
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        if value.is_empty() {
            continue;
        }
        match key {
            "Icon" => {
                entry.icon = Some(value.to_owned());
            }
            "StartupWMClass" => {
                entry.wm_class = Some(value.to_owned());
            }
            "Hidden" if value.eq_ignore_ascii_case("true") => {
                return None;
            }
            _ => {}
        }
    }
    Some(entry)
}

fn read_bounded(path: &Path) -> Option<String> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_ENTRY_BYTES).read_to_string(&mut text).ok()?;
    Some(text)
}

/// `(file count, newest mtime)` over `dirs`: what changes when an app is
/// installed, removed or edited.
fn fingerprint(dirs: &[PathBuf]) -> (usize, Option<SystemTime>) {
    let mut count = 0;
    let mut newest = None;
    for dir in dirs {
        let Ok(meta) = std::fs::metadata(dir) else {
            continue;
        };
        newest = newest.max(meta.modified().ok());
        let Ok(read) = std::fs::read_dir(dir) else {
            continue;
        };
        for item in read.flatten().take(MAX_ENTRIES) {
            count += 1;
            newest = newest.max(item.metadata().ok().and_then(|m| m.modified().ok()));
        }
    }
    (count, newest)
}

/// Resolves app ids to icons, re-reading the app dirs when they change.
#[derive(Debug)]
pub struct AppIcons {
    dirs: Vec<PathBuf>,
    scanned: Option<(usize, Option<SystemTime>)>,
    /// Lower-cased desktop id → `Icon`.
    by_id: HashMap<String, String>,
    /// Lower-cased `StartupWMClass` → `Icon`.
    by_wm_class: HashMap<String, String>,
}

impl AppIcons {
    /// A resolver over `dirs`, in precedence order (the first dir's copy of
    /// a desktop id wins). Nothing is read until the first lookup.
    #[must_use]
    pub fn new(dirs: Vec<PathBuf>) -> AppIcons {
        AppIcons {
            dirs,
            scanned: None,
            by_id: HashMap::new(),
            by_wm_class: HashMap::new(),
        }
    }

    /// [`AppIcons::new`] over [`default_app_dirs`].
    #[must_use]
    pub fn from_env() -> AppIcons {
        AppIcons::new(default_app_dirs())
    }

    /// Re-read the dirs if anything in them changed since the last read.
    pub fn refresh(&mut self) {
        let now = fingerprint(&self.dirs);
        if self.scanned == Some(now) {
            return;
        }
        self.scanned = Some(now);
        self.by_id.clear();
        self.by_wm_class.clear();
        let mut seen = 0usize;
        for dir in &self.dirs {
            let Ok(read) = std::fs::read_dir(dir) else {
                continue;
            };
            let mut paths: Vec<PathBuf> = read
                .flatten()
                .map(|item| item.path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "desktop"))
                .collect();
            paths.sort();
            for path in paths {
                if seen >= MAX_ENTRIES {
                    return;
                }
                seen += 1;
                let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
                    continue;
                };
                let id = id.to_ascii_lowercase();
                if self.by_id.contains_key(&id) {
                    continue;
                }
                let Some(entry) = read_bounded(&path).and_then(|text| parse(&text)) else {
                    continue;
                };
                let Some(icon) = entry.icon else {
                    continue;
                };
                if let Some(class) = entry.wm_class {
                    self.by_wm_class
                        .entry(class.to_ascii_lowercase())
                        .or_insert_with(|| icon.clone());
                }
                self.by_id.insert(id, icon);
            }
        }
    }

    /// The icon for the window or app `app_id` (see the module doc for the
    /// order). `theme` answers step 3's "does the theme have this name".
    pub fn icon_for(&mut self, app_id: &str, theme: &mut IconTheme) -> AppIcon {
        self.refresh();
        let key = app_id
            .strip_suffix(".desktop")
            .unwrap_or(app_id)
            .to_ascii_lowercase();
        if !key.is_empty() {
            let named = self.by_id.get(&key).or_else(|| self.by_wm_class.get(&key));
            // An `Icon=` nothing can draw is no better than none: go on, or
            // the window shows the theme's "missing image".
            if let Some(icon) = named.and_then(|icon| to_icon(icon, theme)) {
                return icon;
            }
            let bare = app_id.strip_suffix(".desktop").unwrap_or(app_id);
            if has_icon(theme, bare) {
                return AppIcon::Named(bare.to_owned());
            }
        }
        AppIcon::Named(GENERIC_APP_ICON.to_owned())
    }
}

/// An `Icon=` value: an absolute path is a file, anything else a theme name.
/// `None` when the file or the name is not there.
fn to_icon(value: &str, theme: &mut IconTheme) -> Option<AppIcon> {
    let path = Path::new(value);
    if path.is_absolute() {
        return path.is_file().then(|| AppIcon::Path(path.to_path_buf()));
    }
    has_icon(theme, value).then(|| AppIcon::Named(value.to_owned()))
}

/// Whether `theme` has an icon called `name`. `lookup` falls back to
/// `image-missing`, so a hit is only a hit when the file found is the name
/// asked for.
pub fn has_icon(theme: &mut IconTheme, name: &str) -> bool {
    theme
        .lookup(name, PROBE_SIZE, 1, false)
        .is_some_and(|file| file.path.file_stem().and_then(|stem| stem.to_str()) == Some(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::roots;

    fn write(dir: &Path, name: &str, text: &str) {
        std::fs::write(dir.join(name), text).expect("write desktop file");
    }

    fn theme() -> IconTheme {
        IconTheme::with_name_and_roots("MiniTheme", roots())
    }

    // Mutation check: drop the lower-casing of the id key and the
    // mixed-case lookup misses.
    #[test]
    fn a_desktop_id_match_wins_case_insensitively() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(
            dir.path(),
            "org.Example.Viewer.desktop",
            "[Desktop Entry]\nName=Viewer\nExec=viewer\nIcon=document-open\n",
        );
        let mut icons = AppIcons::new(vec![dir.path().to_path_buf()]);
        assert_eq!(
            icons.icon_for("org.example.viewer", &mut theme()),
            AppIcon::Named("document-open".into())
        );
        assert_eq!(
            icons.icon_for("org.Example.Viewer.desktop", &mut theme()),
            AppIcon::Named("document-open".into())
        );
    }

    // Mutation check: skip the `by_wm_class` fallback and this returns the
    // generic icon.
    #[test]
    fn a_startup_wm_class_match_names_the_icon() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(
            dir.path(),
            "code.desktop",
            "[Desktop Entry]\nName=Code\nExec=code\nIcon=dual\nStartupWMClass=Code-OSS\n",
        );
        let mut icons = AppIcons::new(vec![dir.path().to_path_buf()]);
        assert_eq!(
            icons.icon_for("code-oss", &mut theme()),
            AppIcon::Named("dual".into())
        );
    }

    // The fixture theme has `document-open`; an app id equal to an icon
    // name needs no desktop file.
    // Mutation check: drop the theme probe and this returns the generic
    // icon.
    #[test]
    fn an_app_id_that_is_an_icon_name_is_used_directly() {
        let mut icons = AppIcons::new(Vec::new());
        assert_eq!(
            icons.icon_for("document-open", &mut theme()),
            AppIcon::Named("document-open".into())
        );
    }

    #[test]
    fn an_unknown_app_gets_the_generic_icon() {
        let mut icons = AppIcons::new(Vec::new());
        assert_eq!(
            icons.icon_for("no.such.app", &mut theme()),
            AppIcon::Named(GENERIC_APP_ICON.into())
        );
        assert_eq!(
            icons.icon_for("", &mut theme()),
            AppIcon::Named(GENERIC_APP_ICON.into())
        );
    }

    // Mutation check: drop the `is_file` test and the second assertion sees
    // the missing file.
    #[test]
    fn an_absolute_icon_value_is_a_path_while_the_file_is_there() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("tool.png");
        std::fs::write(&file, b"png").expect("write the icon");
        write(
            dir.path(),
            "tool.desktop",
            &format!("[Desktop Entry]\nName=Tool\nIcon={}\n", file.display()),
        );
        let mut icons = AppIcons::new(vec![dir.path().to_path_buf()]);
        assert_eq!(
            icons.icon_for("tool", &mut theme()),
            AppIcon::Path(file.clone())
        );
        std::fs::remove_file(&file).expect("remove the icon");
        assert_eq!(
            icons.icon_for("tool", &mut theme()),
            AppIcon::Named(GENERIC_APP_ICON.into())
        );
    }

    // Mutation check: return the named icon unprobed and this is `absent`.
    #[test]
    fn an_icon_the_theme_lacks_falls_through() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "app.desktop", "[Desktop Entry]\nIcon=absent\n");
        let mut icons = AppIcons::new(vec![dir.path().to_path_buf()]);
        assert_eq!(
            icons.icon_for("app", &mut theme()),
            AppIcon::Named(GENERIC_APP_ICON.into())
        );
    }

    // The user dir comes first, so its copy shadows the system's; a
    // `Hidden=true` entry is deleted, not an icon.
    // Mutation check: let a later dir overwrite `by_id` and the first
    // assertion sees the system icon.
    #[test]
    fn the_first_dir_wins_and_hidden_entries_are_skipped() {
        let user = tempfile::tempdir().expect("tempdir");
        let system = tempfile::tempdir().expect("tempdir");
        write(
            user.path(),
            "app.desktop",
            "[Desktop Entry]\nIcon=document-open\n",
        );
        write(system.path(), "app.desktop", "[Desktop Entry]\nIcon=dual\n");
        write(
            system.path(),
            "gone.desktop",
            "[Desktop Entry]\nIcon=parent-only\nHidden=true\n",
        );
        let mut icons = AppIcons::new(vec![user.path().to_path_buf(), system.path().to_path_buf()]);
        assert_eq!(
            icons.icon_for("app", &mut theme()),
            AppIcon::Named("document-open".into())
        );
        assert_eq!(
            icons.icon_for("gone", &mut theme()),
            AppIcon::Named(GENERIC_APP_ICON.into())
        );
    }

    // Keys outside `[Desktop Entry]` (an action group) are not the app's.
    #[test]
    fn keys_outside_the_entry_group_are_ignored() {
        let entry = parse("[Desktop Action new]\nIcon=action\n[Desktop Entry]\nName=A\n")
            .expect("not hidden");
        assert_eq!(entry.icon, None);
    }

    // An app installed after the first lookup is found on the next one.
    // Mutation check: never re-scan once `scanned` is set and the second
    // assertion still sees the generic icon.
    #[test]
    fn a_newly_installed_app_is_picked_up() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut icons = AppIcons::new(vec![dir.path().to_path_buf()]);
        assert_eq!(
            icons.icon_for("late", &mut theme()),
            AppIcon::Named(GENERIC_APP_ICON.into())
        );
        write(dir.path(), "late.desktop", "[Desktop Entry]\nIcon=dual\n");
        assert_eq!(
            icons.icon_for("late", &mut theme()),
            AppIcon::Named("dual".into())
        );
    }
}
