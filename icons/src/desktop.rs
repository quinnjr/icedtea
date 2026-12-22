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
//! 3. [`GENERIC_APP_ICON`].
//!
//! An app without an entry, or whose entry names no icon that can be drawn,
//! has the theme's icon called like its desktop id, if there is one (`foot`),
//! as written or in lower case (`Gimp` → `gimp`).
//!
//! Which copy of an entry counts when several dirs have one is
//! [`entry::scan`](crate::entry::scan)'s rule, the Start menu's as well.
//!
//! [`AppIcons`] is also the only place that says what an `Icon=` value means:
//! an absolute path is that file, anything else a theme name, whose `.png`,
//! `.svg` or `.xpm` ending is dropped (old entries have one). A value nothing
//! can draw (a name the theme lacks or has only as `.xpm`, a file that is
//! gone or broken) counts as no match. That is found out by drawing it, so
//! none of this is for a thread that has a user waiting.
//!
//! What was read is kept until [`AppIcons::refresh`] sees that an application
//! or icon dir, or one of the icons, changed. Nothing here polls: call it when
//! an app appears.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::IconFormat;
use crate::drawn;
pub use crate::entry::AppIcon;
use crate::entry::{self, MAX_ENTRIES};
use crate::theme::{IconListing, IconTheme, PROBE_SIZE, Palette, mtime_of, note_change};

/// How long to wait for the helper that draws one icon, for each size. That is
/// twice the processor time it has: one that is late waited, for a disk or its turn.
const PATIENCE: Duration = Duration::from_secs(2);

/// The theme's generic application icon, the last resort.
pub const GENERIC_APP_ICON: &str = "application-x-executable";

/// Every application dir there is: the Start menu's ([`entry::launch_dirs`])
/// first, so that an app has the same entry here as there, then the rest of
/// XDG's, whose apps have windows too: `$XDG_DATA_HOME/applications` (default
/// `~/.local/share/applications`) and each `$XDG_DATA_DIRS` entry's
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
    let mut dirs = entry::launch_dirs();
    let xdg = data_home
        .into_iter()
        .chain(
            data_dirs
                .split(':')
                .map(PathBuf::from)
                .filter(|path| path.is_absolute()),
        )
        .map(|dir| dir.join("applications"));
    for dir in xdg {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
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
    /// The icons tried out so far.
    probes: HashMap<AppIcon, Probe>,
    /// `fingerprint(dirs)` when they were read; `None` until then.
    scanned: Option<u64>,
    /// Desktop id, as written and lower-cased → the app.
    by_id: HashMap<String, App>,
    /// Lower-cased `StartupWMClass` → the app.
    by_wm_class: HashMap<String, App>,
}

/// What an entry says about its app's icon.
#[derive(Debug, Clone)]
struct App {
    id: String,
    /// The `Icon=` value.
    icon: Option<String>,
}

/// Whether an icon could be drawn.
struct Probe {
    drawn: bool,
    /// Whether it was not for lack of time.
    late: bool,
    /// The file it is drawn from, and when that last changed.
    file: PathBuf,
    mtime: Option<u64>,
}

impl Probe {
    fn is_stale(&self) -> bool {
        mtime_of(&self.file) != self.mtime
            || (self.late && !drawn::is_waiting(&self.file, self.mtime))
    }
}

impl AppIcons {
    /// A resolver over `dirs`, in precedence order ([`entry::scan`] says which copy of
    /// a desktop id wins), and `theme`. Nothing is read until the first
    /// lookup.
    #[must_use]
    pub fn new(dirs: Vec<PathBuf>, mut theme: IconTheme) -> AppIcons {
        theme.set_patience(PATIENCE);
        AppIcons {
            dirs,
            theme,
            icons: None,
            probes: HashMap::new(),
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

    /// Forget what was read if the application or icon dirs changed since, or
    /// an icon that was late is to be tried again.
    /// Returns whether they did, and so whether an earlier answer may now be
    /// another. Costs a `stat` per desktop entry, per icon dir and per icon
    /// asked for.
    pub fn refresh(&mut self) -> bool {
        let apps = self
            .scanned
            .is_some_and(|was| was != fingerprint(&self.dirs));
        if apps {
            self.scanned = None;
        }
        let icons = self.icons.as_ref().is_some_and(IconListing::is_stale)
            || self.probes.values().any(Probe::is_stale);
        if icons {
            self.icons = None;
            self.probes.clear();
            // Whoever draws the answers has a theme of its own.
            note_change();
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
        for entry in entry::scan(&self.dirs) {
            let app = App {
                id: entry.id,
                icon: entry.icon,
            };
            if let Some(class) = entry.wm_class {
                self.by_wm_class
                    .entry(class.to_ascii_lowercase())
                    .or_insert_with(|| app.clone());
            }
            self.by_id
                .entry(app.id.to_ascii_lowercase())
                .or_insert_with(|| app.clone());
            // An id that is all lower case is its own, whatever else is
            // called the same but for that.
            self.by_id.insert(app.id.clone(), app);
        }
    }

    /// The icons that may stand for the window or app `app_id`, best first (see
    /// the module doc for the order). Whether they can be drawn is not known.
    fn candidates(&mut self, app_id: &str) -> Vec<AppIcon> {
        self.scan();
        let bare = app_id.strip_suffix(".desktop").unwrap_or(app_id);
        let key = bare.to_ascii_lowercase();
        let app = self
            .by_id
            .get(bare)
            .or_else(|| self.by_id.get(&key))
            .or_else(|| self.by_wm_class.get(&key))
            .cloned();
        let (id, icon) = match app {
            Some(app) => (app.id, app.icon),
            None => (bare.to_owned(), None),
        };
        let value = icon.as_deref().map(str::trim).unwrap_or_default();
        let lower = id.to_ascii_lowercase();
        let (path, names) = if Path::new(value).is_absolute() {
            (Some(AppIcon::Path(value.into())), vec![&*id, &*lower])
        } else {
            // As it is first: `.svg` may be the end of a reverse-DNS name.
            (None, vec![value, strip_extension(value), &*id, &*lower])
        };
        let listed = names
            .into_iter()
            .filter(|name| self.is_listed(name))
            .map(|name| AppIcon::Named(name.to_owned()));
        path.into_iter().chain(listed).collect()
    }

    /// The icon for the window or app `app_id`.
    pub fn icon_for(&mut self, app_id: &str) -> AppIcon {
        self.candidates(app_id)
            .into_iter()
            .find(|icon| self.is_drawable(icon))
            .unwrap_or_else(|| AppIcon::Named(GENERIC_APP_ICON.to_owned()))
    }

    /// Have the icons of `apps` drawn at `sizes`, in logical pixels: all at
    /// once, where asking for one [after the other](Self::icon_for) would draw
    /// them one after the other, and for every thread that shows them.
    ///
    /// With `patience` for each, it returns the apps whose icon was late: to
    /// ask for one of those now is to be told of another. Without, they are
    /// tried again for as long as it takes.
    pub fn prepare<'a>(
        &mut self,
        apps: &'a [String],
        sizes: &[u32],
        patience: Option<Duration>,
    ) -> Vec<&'a String> {
        let icons: Vec<(&String, AppIcon)> = apps
            .iter()
            .filter_map(|app| Some((app, self.candidates(app).into_iter().next()?)))
            .collect();
        let asked: Vec<AppIcon> = icons.iter().map(|(_, icon)| icon.clone()).collect();
        let late = self.theme.prepare(
            &asked,
            sizes,
            patience.unwrap_or(PATIENCE),
            patience.is_none(),
        );
        icons
            .into_iter()
            .filter(|(_, icon)| late.contains(icon))
            .map(|(app, _)| app)
            .collect()
    }

    /// Whether the theme has a file for an icon called `name`.
    fn is_listed(&mut self, name: &str) -> bool {
        self.icons
            .get_or_insert_with(|| self.theme.listing())
            .names
            .contains(name)
    }

    /// Whether the theme has an icon called `name` that can be drawn.
    pub fn has(&mut self, name: &str) -> bool {
        // Most names asked for are of no icon, which this is quicker to tell.
        self.is_listed(name) && self.is_drawable(&AppIcon::Named(name.to_owned()))
    }

    /// Whether drawing `icon` gives a picture, found out by drawing it once.
    /// A file is timed before it is read: a change in between is then seen by
    /// the next `refresh`, not lost.
    fn is_drawable(&mut self, icon: &AppIcon) -> bool {
        if let Some(probe) = self.probes.get(icon) {
            return probe.drawn;
        }
        let (file, mtime, drawn) = match icon {
            AppIcon::Named(name) => {
                let Some(probe) = self.theme.probe(name) else {
                    return false;
                };
                probe
            }
            AppIcon::Path(file) => {
                let mtime = mtime_of(file);
                let drawn = file.is_file()
                    && self
                        .theme
                        .render_path(file.clone(), PROBE_SIZE, 1, false, &Palette::black())
                        .is_some();
                (file.clone(), mtime, drawn)
            }
        };
        if self.probes.len() >= MAX_ENTRIES {
            self.probes.clear();
        }
        let probe = Probe {
            drawn,
            late: !drawn && drawn::is_late(&file, mtime),
            file,
            mtime,
        };
        self.probes.insert(icon.clone(), probe);
        drawn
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
        assert!(icons.refresh(), "an icon's own file counts");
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
        let dir = tempfile::tempdir().expect("tempdir");
        write(
            dir.path(),
            "app.desktop",
            "[Desktop Action new]\nIcon=dual\n[Desktop Entry]\nName=A\n",
        );
        let mut icons = AppIcons::new(vec![dir.path().to_path_buf()], theme());
        assert_eq!(
            icons.icon_for("app"),
            AppIcon::Named(GENERIC_APP_ICON.into())
        );
    }

    // The user's copy counts though it names no icon, as in the Start menu;
    // one that hides the app is still the last word on it.
    // Mutation check: pass over a hidden copy in `entry::counting`, or
    // go on to the next copy after a hidden one.
    #[test]
    fn the_entry_that_counts_is_the_one_the_start_menu_shows() {
        let user = tempfile::tempdir().expect("tempdir");
        let system = tempfile::tempdir().expect("tempdir");
        let full = |keys: &str| format!("[Desktop Entry]\nName=A\nExec=a\n{keys}");
        write(user.path(), "plain.desktop", &full(""));
        write(system.path(), "plain.desktop", &full("Icon=dual\n"));
        for (name, key) in [("off", "NoDisplay=true"), ("gone", "Hidden=true")] {
            let file = format!("{name}.desktop");
            write(user.path(), &file, &full(&format!("Icon=dual\n{key}\n")));
            write(system.path(), &file, &full("Icon=document-open\n"));
        }
        // Hidden everywhere, but it may have a window.
        write(
            system.path(),
            "helper.desktop",
            &full("Icon=dual\nNoDisplay=true\n"),
        );
        let dirs = vec![user.path().to_path_buf(), system.path().to_path_buf()];
        let mut icons = AppIcons::new(dirs, theme());
        for (app, icon) in [
            ("plain", GENERIC_APP_ICON),
            ("off", "dual"),
            ("gone", GENERIC_APP_ICON),
            ("helper", "dual"),
        ] {
            assert_eq!(icons.icon_for(app), AppIcon::Named(icon.into()), "{app}");
        }
    }

    // Two apps may have ids that differ by case only; a window's id need not
    // be written as either.
    // Mutation check: key `by_id` by the lower-cased id alone.
    #[test]
    fn an_exact_id_beats_one_in_another_case() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "App.desktop", "[Desktop Entry]\nIcon=dual\n");
        write(
            dir.path(),
            "app.desktop",
            "[Desktop Entry]\nIcon=document-open\n",
        );
        let mut icons = AppIcons::new(vec![dir.path().to_path_buf()], theme());
        assert_eq!(icons.icon_for("App"), AppIcon::Named("dual".into()));
        assert_eq!(
            icons.icon_for("app"),
            AppIcon::Named("document-open".into())
        );
    }

    /// A theme of one 48px dir under `root`, and that dir.
    fn small_theme(root: &Path) -> (IconTheme, PathBuf) {
        let apps = root.join("hicolor/48x48/apps");
        std::fs::create_dir_all(&apps).expect("theme dirs");
        write(
            &root.join("hicolor"),
            "index.theme",
            "[Icon Theme]\nDirectories=48x48/apps\n[48x48/apps]\nSize=48\n",
        );
        let theme = IconTheme::with_name_and_roots("hicolor", vec![root.to_path_buf()]);
        (theme, apps)
    }

    // An icon that is overwritten in place changes no dir.
    // Mutation check: leave the probes out of `refresh`, or answer `has` from
    // the listing.
    #[test]
    fn an_icon_counts_once_it_decodes() {
        let root = tempfile::tempdir().expect("tempdir");
        let (theme, apps) = small_theme(root.path());
        let file = apps.join("late.png");
        std::fs::write(&file, "half of an icon").expect("a broken icon");
        let mut icons = AppIcons::new(Vec::new(), theme);
        assert_eq!(
            icons.icon_for("late"),
            AppIcon::Named(GENERIC_APP_ICON.into())
        );
        assert!(!icons.refresh(), "nothing changed");
        std::fs::copy(roots()[0].join("MiniTheme/16x16/actions/dual.png"), &file)
            .expect("the whole icon");
        assert!(icons.refresh());
        assert_eq!(icons.icon_for("late"), AppIcon::Named("late".into()));
    }

    // One bad size does not cost the icon, which was tried at another.
    // Mutation check: let `render_named` give up on the first file.
    #[test]
    fn an_icon_with_one_broken_size_is_drawn_from_another() {
        let root = tempfile::tempdir().expect("tempdir");
        let hicolor = root.path().join("hicolor");
        for dir in ["16x16", "48x48"] {
            std::fs::create_dir_all(hicolor.join(dir)).expect("theme dirs");
        }
        write(
            &hicolor,
            "index.theme",
            "[Icon Theme]\nDirectories=16x16,48x48\n[16x16]\nSize=16\n[48x48]\nSize=48\n",
        );
        write(&hicolor, "16x16/app.png", "not a png");
        let art = roots()[0].join("MiniTheme/16x16/actions/dual.png");
        std::fs::copy(art, hicolor.join("48x48/app.png")).expect("the good one");
        let theme = IconTheme::with_name_and_roots("hicolor", vec![root.path().to_path_buf()]);
        let mut icons = AppIcons::new(Vec::new(), theme);
        assert_eq!(icons.icon_for("app"), AppIcon::Named("app".into()));
        let drawn = icons.theme().render("app", 16, 1, false, &Palette::black());
        assert_eq!(drawn.expect("the 48px one").width(), 16);
    }

    // The theme that draws the answers is another than the one that found
    // them.
    // Mutation check: drop `note_change` from `refresh`, and the painter
    // keeps the old file; remember the fallback in `lookup` under `app`, and
    // it has the fallback for good.
    #[test]
    fn an_app_updated_under_the_painter_has_its_new_icon() {
        let root = tempfile::tempdir().expect("tempdir");
        let (theme, apps) = small_theme(root.path());
        let (mut painter, _) = small_theme(root.path());
        let art = roots()[0].join("MiniTheme/16x16/actions/dual.png");
        std::fs::copy(&art, apps.join("app.png")).expect("the icon");
        std::fs::copy(&art, apps.join("image-missing.png")).expect("the fallback");
        let path_of =
            |painter: &mut IconTheme| painter.lookup("app", 48, 1, false).expect("found").path;
        let mut icons = AppIcons::new(Vec::new(), theme);
        icons.icon_for("app");
        assert_eq!(path_of(&mut painter), apps.join("app.png"));

        std::fs::remove_file(apps.join("app.png")).expect("the old version goes");
        painter.render("app", 48, 1, false, &Palette::black());
        assert_eq!(path_of(&mut painter), apps.join("image-missing.png"));
        std::fs::write(
            apps.join("app.svg"),
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"/>"#,
        )
        .expect("the new one");
        std::thread::sleep(std::time::Duration::from_millis(1050));
        assert_eq!(
            path_of(&mut painter),
            apps.join("app.svg"),
            "even if nobody refreshes"
        );
        // A better file for the same name, while the first is still there.
        std::fs::copy(&art, apps.join("app.png")).expect("a png again");
        assert_eq!(path_of(&mut painter), apps.join("app.svg"));
        assert!(icons.refresh());
        assert_eq!(path_of(&mut painter), apps.join("app.png"));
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
        let palette = Palette::black();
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
