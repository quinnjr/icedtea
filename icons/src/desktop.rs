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
//! [`AppIcons`] is also the only place that says what an `Icon=` value means:
//! an absolute path is that file, anything else a theme name, whose `.png`,
//! `.svg` or `.xpm` ending is dropped (old entries have one). A value nothing
//! can draw (a name the theme lacks or has only as `.xpm`, a file that is
//! gone or broken) counts as no match.
//!
//! What was read is kept until [`AppIcons::refresh`] sees that an application
//! or icon dir changed. Nothing here polls: call it when an app appears.
//!
//! Only the keys this needs are read (`Icon`, `StartupWMClass`, `Hidden`),
//! and every read is bounded: a hostile or huge file in a data dir costs a
//! skipped entry, never memory.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};

use crate::IconFormat;
use crate::Rgba;
use crate::theme::{IconListing, IconTheme, Palette};

/// The theme's generic application icon, the last resort.
pub const GENERIC_APP_ICON: &str = "application-x-executable";

/// The most bytes read from one `.desktop` file. Real entries are a few KiB,
/// even with every translation.
const MAX_ENTRY_BYTES: u64 = 256 * 1024;

/// The most `.desktop` files indexed across all dirs.
const MAX_ENTRIES: usize = 8192;

/// The size an absolute path is test-drawn at. Any size works: a file that
/// draws at one draws at every other.
const PROBE_SIZE: u32 = 48;

/// What stands for an app.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AppIcon {
    /// A theme icon name, looked up through the [`IconTheme`].
    Named(String),
    /// An absolute path from an `Icon=` key, drawn as that file.
    Path(PathBuf),
}

impl AppIcon {
    /// Whether it is drawn in the text's color, not its own.
    #[must_use]
    pub fn is_symbolic(&self) -> bool {
        match self {
            AppIcon::Named(name) => name.ends_with("-symbolic"),
            AppIcon::Path(path) => crate::lookup::path_is_symbolic(path),
        }
    }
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

/// A hash of every file name, size and modification time in `dirs`: it changes
/// when an app is installed, removed or edited.
fn fingerprint(dirs: &[PathBuf]) -> u64 {
    let mut hash = DefaultHasher::new();
    for dir in dirs {
        let Ok(read) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut files: Vec<_> = read
            .flatten()
            .take(MAX_ENTRIES)
            .map(|item| {
                let meta = std::fs::metadata(item.path()).ok();
                (
                    item.file_name(),
                    meta.map(|meta| (meta.len(), meta.modified().ok())),
                )
            })
            .collect();
        files.sort();
        (dir, files).hash(&mut hash);
    }
    hash.finish()
}

/// `value` without a trailing `.png`, `.svg` or `.xpm`: a theme name has none,
/// but entries older than icon themes do.
fn strip_extension(value: &str) -> &str {
    value
        .rsplit_once('.')
        .filter(|(stem, ext)| !stem.is_empty() && IconFormat::from_extension(ext).is_some())
        .map_or(value, |(stem, _)| stem)
}

/// Resolves apps to icons the icon theme can draw.
pub struct AppIcons {
    dirs: Vec<PathBuf>,
    theme: IconTheme,
    /// The icon names the theme has; read when first needed.
    icons: Option<IconListing>,
    /// `fingerprint(dirs)` when they were read; `None` until then.
    scanned: Option<u64>,
    /// Lower-cased desktop id → `Icon`.
    by_id: HashMap<String, String>,
    /// Lower-cased `StartupWMClass` → `Icon`.
    by_wm_class: HashMap<String, String>,
}

impl AppIcons {
    /// A resolver over `dirs`, in precedence order (the first dir's copy of
    /// a desktop id wins), and `theme`. Nothing is read until the first
    /// lookup.
    #[must_use]
    pub fn new(dirs: Vec<PathBuf>, theme: IconTheme) -> AppIcons {
        AppIcons {
            dirs,
            theme,
            icons: None,
            scanned: None,
            by_id: HashMap::new(),
            by_wm_class: HashMap::new(),
        }
    }

    /// [`AppIcons::new`] over [`default_app_dirs`] and the session's theme.
    #[must_use]
    pub fn from_env() -> AppIcons {
        AppIcons::new(default_app_dirs(), IconTheme::from_env())
    }

    /// Forget what was read if the application or icon dirs changed since.
    /// Returns whether they did, and so whether an earlier answer may now be
    /// another. Costs a `stat` per desktop entry and per icon dir.
    pub fn refresh(&mut self) -> bool {
        let apps = self
            .scanned
            .is_some_and(|was| was != fingerprint(&self.dirs));
        if apps {
            self.scanned = None;
        }
        let icons = self.icons.as_ref().is_some_and(IconListing::is_stale);
        if icons {
            self.icons = None;
            self.theme.reload();
        }
        apps || icons
    }

    /// Read the application dirs, unless they have been.
    fn scan(&mut self) {
        if self.scanned.is_some() {
            return;
        }
        // Before the files: a change while they are read is then seen by the
        // next `refresh`, not lost.
        self.scanned = Some(fingerprint(&self.dirs));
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
    /// order).
    pub fn icon_for(&mut self, app_id: &str) -> AppIcon {
        self.scan();
        let bare = app_id.strip_suffix(".desktop").unwrap_or(app_id);
        let key = bare.to_ascii_lowercase();
        let value = self
            .by_id
            .get(&key)
            .or_else(|| self.by_wm_class.get(&key))
            .cloned();
        self.icon_for_entry(bare, value.as_deref())
    }

    /// [`icon_for`](Self::icon_for) the app `id` whose desktop entry the
    /// caller has read: `icon` is its `Icon=` value.
    pub fn icon_for_entry(&mut self, id: &str, icon: Option<&str>) -> AppIcon {
        if let Some(icon) = icon.and_then(|value| self.resolve(value)) {
            return icon;
        }
        if self.has(id) {
            return AppIcon::Named(id.to_owned());
        }
        AppIcon::Named(GENERIC_APP_ICON.to_owned())
    }

    /// What the `Icon=` value `value` names, or `None` when that cannot be
    /// drawn.
    pub fn resolve(&mut self, value: &str) -> Option<AppIcon> {
        let value = value.trim();
        let path = Path::new(value);
        if path.is_absolute() {
            // Drawn, not only looked for: a caller has nothing else to show
            // when the file turns out broken. The theme keeps the document.
            let black = Palette::for_color(Rgba {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 1.0,
            });
            let drawn = path.is_file()
                && self
                    .theme
                    .render_path(path.to_path_buf(), PROBE_SIZE, 1, false, &black)
                    .is_some();
            return drawn.then(|| AppIcon::Path(path.to_path_buf()));
        }
        // As it is first: `.svg` may be the end of a reverse-DNS name.
        [value, strip_extension(value)]
            .into_iter()
            .find(|name| self.has(name))
            .map(|name| AppIcon::Named(name.to_owned()))
    }

    /// Whether the theme has an icon called `name` that can be drawn.
    pub fn has(&mut self, name: &str) -> bool {
        self.icons
            .get_or_insert_with(|| self.theme.listing())
            .names
            .contains(name)
    }

    /// The theme the answers are drawn with.
    pub fn theme(&mut self) -> &mut IconTheme {
        &mut self.theme
    }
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
        let mut icons = AppIcons::new(vec![dir.path().to_path_buf()], theme());
        assert_eq!(
            icons.icon_for("org.example.viewer"),
            AppIcon::Named("document-open".into())
        );
        assert_eq!(
            icons.icon_for("org.Example.Viewer.desktop"),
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
        let mut icons = AppIcons::new(vec![dir.path().to_path_buf()], theme());
        assert_eq!(icons.icon_for("code-oss"), AppIcon::Named("dual".into()));
    }

    // The fixture theme has `document-open`; an app id equal to an icon
    // name needs no desktop file.
    // Mutation check: drop the theme probe and this returns the generic
    // icon.
    #[test]
    fn an_app_id_that_is_an_icon_name_is_used_directly() {
        let mut icons = AppIcons::new(Vec::new(), theme());
        assert_eq!(
            icons.icon_for("document-open"),
            AppIcon::Named("document-open".into())
        );
    }

    #[test]
    fn an_unknown_app_gets_the_generic_icon() {
        let mut icons = AppIcons::new(Vec::new(), theme());
        assert_eq!(
            icons.icon_for("no.such.app"),
            AppIcon::Named(GENERIC_APP_ICON.into())
        );
        assert_eq!(icons.icon_for(""), AppIcon::Named(GENERIC_APP_ICON.into()));
    }

    // Mutation check: drop the `is_file` test and the second assertion sees
    // the missing file.
    #[test]
    fn an_absolute_icon_value_is_a_path_while_the_file_is_there() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("tool.png");
        let png = roots()[0].join("MiniTheme/16x16/actions/dual.png");
        std::fs::copy(png, &file).expect("write the icon");
        write(
            dir.path(),
            "tool.desktop",
            &format!("[Desktop Entry]\nName=Tool\nIcon={}\n", file.display()),
        );
        let mut icons = AppIcons::new(vec![dir.path().to_path_buf()], theme());
        assert_eq!(icons.icon_for("tool"), AppIcon::Path(file.clone()));
        std::fs::remove_file(&file).expect("remove the icon");
        assert_eq!(
            icons.icon_for("tool"),
            AppIcon::Named(GENERIC_APP_ICON.into())
        );
    }

    // Mutation check: return the named icon unprobed and this is `absent`.
    #[test]
    fn an_icon_the_theme_lacks_falls_through() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "app.desktop", "[Desktop Entry]\nIcon=absent\n");
        let mut icons = AppIcons::new(vec![dir.path().to_path_buf()], theme());
        assert_eq!(
            icons.icon_for("app"),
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
        let mut icons = AppIcons::new(
            vec![user.path().to_path_buf(), system.path().to_path_buf()],
            theme(),
        );
        assert_eq!(
            icons.icon_for("app"),
            AppIcon::Named("document-open".into())
        );
        assert_eq!(
            icons.icon_for("gone"),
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

    // An app installed after the first lookup is found after a refresh.
    // Mutation check: keep `scanned` in `refresh` and the second assertion
    // still sees the generic icon.
    #[test]
    fn a_newly_installed_app_is_picked_up() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut icons = AppIcons::new(vec![dir.path().to_path_buf()], theme());
        assert_eq!(
            icons.icon_for("late"),
            AppIcon::Named(GENERIC_APP_ICON.into())
        );
        assert!(!icons.refresh(), "nothing changed");
        write(dir.path(), "late.desktop", "[Desktop Entry]\nIcon=dual\n");
        assert!(icons.refresh());
        assert_eq!(icons.icon_for("late"), AppIcon::Named("dual".into()));
    }

    // Mutation check: watch only the theme's own dir, not the ones the icons
    // are in, and the new icon stays unknown; drop `reload` and the icon that
    // moved is `image-missing`.
    #[test]
    fn a_new_or_moved_icon_is_picked_up() {
        let root = tempfile::tempdir().expect("tempdir");
        let hicolor = root.path().join("hicolor");
        let fixture = roots()[0].clone();
        let png = fixture.join("MiniTheme/16x16/actions/dual.png");
        std::fs::create_dir_all(hicolor.join("48x48/apps")).expect("theme dirs");
        write(
            &hicolor,
            "index.theme",
            "[Icon Theme]\nDirectories=48x48/apps,16x16/apps\n\
             [48x48/apps]\nSize=48\n[16x16/apps]\nSize=16\n",
        );
        let theme = IconTheme::with_name_and_roots("hicolor", vec![root.path().to_path_buf()]);
        let mut icons = AppIcons::new(Vec::new(), theme);
        assert_eq!(
            icons.icon_for("late"),
            AppIcon::Named(GENERIC_APP_ICON.into())
        );
        assert!(!icons.refresh(), "nothing changed");

        std::fs::copy(&png, hicolor.join("48x48/apps/late.png")).expect("install an icon");
        assert!(icons.refresh());
        assert_eq!(icons.icon_for("late"), AppIcon::Named("late".into()));
        assert!(!icons.refresh());

        // Into a dir that was not there before.
        std::fs::create_dir_all(hicolor.join("16x16/apps")).expect("theme dir");
        assert!(icons.refresh(), "a new dir is a change");
        icons.icon_for("late");
        let palette = Palette::for_color(Rgba {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        });
        assert!(
            icons
                .theme()
                .render("late", 16, 1, false, &palette)
                .is_some()
        );
        std::fs::rename(
            hicolor.join("48x48/apps/late.png"),
            hicolor.join("16x16/apps/late.png"),
        )
        .expect("move the icon");
        // Even one who never refreshes finds a hit that moved.
        assert!(
            icons
                .theme()
                .render("late", 16, 1, false, &palette)
                .is_some()
        );
        assert!(icons.refresh());
        assert_eq!(icons.icon_for("late"), AppIcon::Named("late".into()));
    }
}
