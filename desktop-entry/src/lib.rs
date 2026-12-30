//! The one reader of `.desktop` files, for every process there is: the Start
//! menu, the taskbar and the app icons (as `icedtea_icons::entry`), the
//! compositor, which launches from them, and the registry's scan.
//!
//! What a file says, and which of an app's files counts where several dirs
//! have one, is decided here alone. What each of them does with the answer is
//! its own affair:
//!
//! | who | takes an app when |
//! |---|---|
//! | Start menu | it is [shown](DesktopEntry::shown) |
//! | compositor | it is shown and [launchable](DesktopEntry::launchable) |
//! | registry | it is shown and its `Exec` parses |
//! | app icons | it is there, shown or not: it may have windows |
//!
//! Every malformed input yields `None` (total parse, never panics), and every
//! read is bounded: a hostile or huge file costs a skipped entry, not memory.
//!
//! Only the `[Desktop Entry]` group is read, and of a key that is there twice
//! the first. An entry without a `Type` is taken for an application.

pub mod exec;
pub mod user_dirs;

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{File, Metadata};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

/// Desktop name this session shows up as for `OnlyShowIn`/`NotShowIn`.
pub const SHOW_IN_ENV: &str = "icedtea";

/// The largest `.desktop` file read. Real entries are a few KiB, some tens
/// with every translation. A larger one is skipped, not cut short: what is cut
/// off might be what hides the app.
pub const MAX_ENTRY_BYTES: u64 = 1 << 20;

/// The most `.desktop` files looked at across all dirs.
pub const MAX_ENTRIES: usize = 8192;

/// How far below an application dir its entries can be.
const MAX_DEPTH: usize = 4;

/// The most dirs below one application dir that are looked into.
const MAX_SUBDIRS: usize = 1024;

/// What stands for an app.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AppIcon {
    /// A theme icon name.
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
            AppIcon::Path(path) => path_is_symbolic(path),
        }
    }
}

/// Whether the icon file `path` is a symbolic one, by its name or by a dir it
/// is in.
#[must_use]
pub fn path_is_symbolic(path: &Path) -> bool {
    let stem_symbolic = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.ends_with("-symbolic"));
    let dir_symbolic = path
        .components()
        .any(|c| c.as_os_str().eq_ignore_ascii_case("symbolic"));
    stem_symbolic || dir_symbolic
}

/// Where programs put what they have for the desktop, in precedence order:
/// `$XDG_DATA_HOME` (default `~/.local/share`), then each of `$XDG_DATA_DIRS`
/// (default `/usr/local/share:/usr/share`). Each once, and none that is
/// relative, which the XDG spec has ignored.
#[must_use]
pub fn data_dirs() -> Vec<PathBuf> {
    let var = |name| std::env::var_os(name);
    data_dirs_from(var("HOME"), var("XDG_DATA_HOME"), var("XDG_DATA_DIRS"))
}

fn data_dirs_from(
    home: Option<OsString>,
    data_home: Option<OsString>,
    data_dirs: Option<OsString>,
) -> Vec<PathBuf> {
    let own = data_home
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| Some(PathBuf::from(home?).join(".local/share")));
    let shared = data_dirs
        .filter(|dirs| !dirs.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    let mut dirs: Vec<PathBuf> = Vec::new();
    for dir in own.into_iter().chain(std::env::split_paths(&shared)) {
        if dir.is_absolute() && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// The application dirs, in precedence order: `applications` in each of the
/// [`data_dirs`]. The Start menu lists these, the compositor launches from
/// them, the app icons and the registry's scan read them. They are the same
/// for all: what the menu shows can be launched.
///
/// Whoever can write to one can run code as this user, so all of them are
/// trusted, for this reason: they are the user's own, or named by the
/// environment the session was started with. Who sets that has `PATH` too, and
/// needs no `.desktop` file. The defaults are the user's and root's, and so are
/// those a system adds, such as Flatpak's `exports/share`.
///
/// No dir is trusted for more than what is in it: a link in any of them is
/// followed only to a file that none but its maker and root can write. One to
/// another dir is not followed at all: what is in there would each need that
/// check, down to the last dir.
#[must_use]
pub fn app_dirs() -> Vec<PathBuf> {
    let dirs = data_dirs().into_iter();
    dirs.map(|dir| dir.join("applications")).collect()
}

/// Tells the file or dir at `path`, as it is now, from any other and from
/// itself at another time; `None` if there is none. The same in every process
/// of a program.
///
/// The time it was modified is not enough. Flatpak and Nix set that to the
/// same for every file, so an update has it too; but it is another file, which
/// its device, inode and size tell, or else the time that no program can set.
#[must_use]
pub fn stamp(path: &Path) -> Option<u64> {
    let meta = std::fs::metadata(path).ok()?;
    let mut hasher = DefaultHasher::new();
    (meta.dev(), meta.ino(), meta.len()).hash(&mut hasher);
    (meta.mtime(), meta.mtime_nsec()).hash(&mut hasher);
    (meta.ctime(), meta.ctime_nsec()).hash(&mut hasher);
    Some(hasher.finish())
}

/// A hash of every `.desktop` file under `dirs` and its [`stamp`]: it changes
/// when an app is installed, removed or edited. No file is read for it.
#[must_use]
pub fn fingerprint(dirs: &[PathBuf]) -> u64 {
    let mut hasher = DefaultHasher::new();
    for path in desktop_paths(dirs) {
        (&path, stamp(&path)).hash(&mut hasher);
    }
    hasher.finish()
}

/// Every `*.desktop` path under `dirs`, in dir order, and in each those of the
/// dir itself by name and then those of each dir in it.
/// Unreadable dirs are skipped, never fatal.
#[must_use]
pub fn desktop_paths(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let files = desktop_files(dirs, MAX_DEPTH).into_iter();
    files.map(|(_, path)| path).collect()
}

/// [`desktop_paths`], down to `depth` dirs below each of `dirs`, with the id of
/// each app: its path from there, with `-` for each `/`, as the specification has
/// it (`applications/kde/foo.desktop` is `kde-foo`). `None` if that is not text.
fn desktop_files(dirs: &[PathBuf], depth: usize) -> Vec<(Option<String>, PathBuf)> {
    let mut out = Vec::new();
    for dir in dirs {
        let mut left = MAX_SUBDIRS;
        add_files(dir, Some(""), depth, &mut left, &mut out);
    }
    out.truncate(MAX_ENTRIES);
    out
}

/// Add the files in `dir`, whose ids begin with `prefix`, to `out`, and then those
/// in up to `left` dirs below it.
fn add_files(
    dir: &Path,
    prefix: Option<&str>,
    depth: usize,
    left: &mut usize,
    out: &mut Vec<(Option<String>, PathBuf)>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let (mut files, mut below) = (Vec::new(), Vec::new());
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            below.push(path);
        } else if path.extension().is_some_and(|ext| ext == "desktop") {
            files.push(path);
        }
    }
    files.sort();
    below.sort();
    let id = |name: Option<&std::ffi::OsStr>| Some(format!("{}{}", prefix?, name?.to_str()?));
    out.extend(files.into_iter().map(|path| (id(path.file_stem()), path)));
    for dir in below {
        if depth == 0 || *left == 0 || out.len() >= MAX_ENTRIES {
            return;
        }
        *left -= 1;
        let prefix = id(dir.file_name()).map(|id| id + "-");
        add_files(&dir, prefix.as_deref(), depth - 1, left, out);
    }
}

/// Where an app with this `id` can be in `dir`, in the order that [`desktop_files`]
/// comes by them.
fn places(dir: &Path, id: &str, depth: usize) -> Vec<PathBuf> {
    let mut places = vec![dir.join(format!("{id}.desktop"))];
    if depth == 0 {
        return places;
    }
    for (at, _) in id.match_indices('-') {
        let (name, rest) = (&id[..at], &id[at + 1..]);
        let below = dir.join(name);
        let is_dir = || std::fs::symlink_metadata(&below).is_ok_and(|meta| meta.is_dir());
        if !["", ".", ".."].contains(&name) && is_dir() {
            places.extend(self::places(&below, rest, depth - 1));
        }
    }
    places
}

/// Every app under `dirs`, once each, in the order they are found, by the copy
/// that counts where several dirs have one: the first that says anything.
///
/// The user's copy thereby has the last word, also when all it does is hide
/// the app. `Hidden=true` means that the app is deleted, and a `Type` other
/// than `Application` that there is none, so those are left out. Passed over
/// are copies that [cannot be read](read_entry) and those that have no name or
/// no program and do not hide the app either. Where all are like that, the
/// first that can be read stands for the app: it cannot be launched, but it
/// may have windows.
#[must_use]
pub fn scan(dirs: &[PathBuf]) -> Vec<DesktopEntry> {
    scan_by(dirs, MAX_DEPTH, locale_from_env().as_ref(), |entry| {
        entry.nodisplay
    })
}

/// [`scan`], with the names in `locale`, and of the autostart entries under
/// `dirs`: these are turned off by `X-GNOME-Autostart-enabled=false`, while
/// `NoDisplay` says nothing about them. Those are in the dirs themselves, and
/// what is below is none.
#[must_use]
pub fn scan_autostart(dirs: &[PathBuf], locale: Option<&Locale>) -> Vec<DesktopEntry> {
    scan_by(dirs, 0, locale, |entry| entry.autostart == Some(false))
}

/// [`scan`], with the names in `locale`.
#[must_use]
pub fn scan_in(dirs: &[PathBuf], locale: Option<&Locale>) -> Vec<DesktopEntry> {
    scan_by(dirs, MAX_DEPTH, locale, |entry| entry.nodisplay)
}

fn scan_by(
    dirs: &[PathBuf],
    depth: usize,
    locale: Option<&Locale>,
    off: impl Fn(&DesktopEntry) -> bool,
) -> Vec<DesktopEntry> {
    let mut apps: Vec<(String, Vec<PathBuf>)> = Vec::new();
    let mut at: HashMap<String, usize> = HashMap::new();
    for (id, path) in desktop_files(dirs, depth) {
        let Some(id) = id else {
            continue;
        };
        let at = *at.entry(id.clone()).or_insert_with(|| {
            apps.push((id, Vec::new()));
            apps.len() - 1
        });
        apps[at].1.push(path);
    }
    apps.into_iter()
        .filter_map(|(id, paths)| Some(counting(&id, paths, locale, &off)?.1))
        .collect()
}

/// The file and entry of the app `id` under `dirs`: the copy [`scan`] has.
#[must_use]
pub fn find(id: &str, dirs: &[PathBuf]) -> Option<(PathBuf, DesktopEntry)> {
    if id.contains('/') {
        return None;
    }
    let paths = dirs.iter().flat_map(|dir| places(dir, id, MAX_DEPTH));
    counting(id, paths, locale_from_env().as_ref(), &|entry| {
        entry.nodisplay
    })
}

/// Which of the copies of the app `id`'s entry counts ([`scan`] has the rule),
/// given their paths in the order of their dirs. `off` finds that a copy turns
/// the app off, which needs no name or program.
fn counting(
    id: &str,
    paths: impl IntoIterator<Item = PathBuf>,
    locale: Option<&Locale>,
    off: &impl Fn(&DesktopEntry) -> bool,
) -> Option<(PathBuf, DesktopEntry)> {
    let mut first = None;
    for path in paths {
        let Some(entry) = read_entry(id, &path, locale) else {
            continue;
        };
        if entry.hidden || !entry.application {
            return None;
        }
        if entry.is_complete() || off(&entry) {
            return Some((path, entry));
        }
        first.get_or_insert((path, entry));
    }
    first
}

/// Read and parse one `.desktop` file, which may lack what a launchable one
/// needs ([`DesktopEntry::shown`]).
///
/// `None` for what is not a file of text with a `[Desktop Entry]` group, for
/// one larger than [`MAX_ENTRY_BYTES`], and for a symlink to a file that
/// somebody else could have written ([`link_is_safe`]).
fn read_entry(id: &str, path: &Path, locale: Option<&Locale>) -> Option<DesktopEntry> {
    use std::io::Read;
    // Before it is opened: opening a pipe waits for its other end.
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let file = File::open(path).ok()?;
    // Of the file that is read, whatever `path` leads to by now.
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    if !link_is_safe(&std::fs::symlink_metadata(path).ok()?, &meta) {
        tracing::warn!(path = %path.display(), "skipping a link to a file others can write");
        return None;
    }
    let mut text = String::new();
    file.take(MAX_ENTRY_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    if text.len() as u64 > MAX_ENTRY_BYTES {
        tracing::warn!(path = %path.display(), "skipping an oversized .desktop file");
        return None;
    }
    parse_any(id, &text, locale)
}

/// Whether the program in `target` may be run, reached by `link`, which is the
/// file itself where there is no link.
///
/// Dotfile managers and Flatpak put links into the application dirs, so not
/// every link is refused. Whoever made this one could have written a file with
/// any program in its place, and so could root; a link to a file only they can
/// write gives nobody anything new. A link to anyone else's would hand them
/// this session, so that is not followed.
fn link_is_safe(link: &Metadata, target: &Metadata) -> bool {
    let owners = (target.uid(), target.gid());
    !link.is_symlink()
        || only_theirs(link.uid(), owners, target.mode(), |group| {
            let read = |path| std::fs::read_to_string(path).unwrap_or_default();
            is_private_group(&read("/etc/passwd"), &read("/etc/group"), link.uid(), group)
        })
}

/// Whether none but `user` and root can write a file of the user and group
/// `file` with this `mode`. `private` says whether a group is only that user.
fn only_theirs(user: u32, file: (u32, u32), mode: u32, private: impl FnOnce(u32) -> bool) -> bool {
    let owned = [0, user].contains(&file.0);
    owned && mode & 0o002 == 0 && (mode & 0o020 == 0 || file.1 == 0 || private(file.1))
}

/// Whether nobody but `user` is in `group`, their primary one, by what the
/// files `passwd` and `groups` say: many systems give everyone a group of
/// their own, and let it write what they make.
///
/// Accounts can come from elsewhere (LDAP, say). A group that is not in the
/// file is not taken for private: who else is in it cannot be told.
fn is_private_group(passwd: &str, groups: &str, user: u32, group: u32) -> bool {
    let is = |field: Option<&&str>, id: u32| field.is_some_and(|field| field.parse() == Ok(id));
    let rows = |file| str::lines(file).map(|line| line.split(':').collect::<Vec<&str>>());
    let mut name = None;
    for row in rows(passwd).filter(|row| is(row.get(3), group)) {
        if !is(row.get(2), user) {
            return false;
        }
        name = row.first().copied();
    }
    let mut listed = rows(groups).filter(|row| is(row.get(2), group)).peekable();
    let Some(name) = name.filter(|_| listed.peek().is_some()) else {
        return false;
    };
    listed.all(|row| {
        let members = row.get(3).copied().unwrap_or_default();
        members
            .split(',')
            .map(str::trim)
            .all(|member| member.is_empty() || member == name)
    })
}

/// An application, as its `.desktop` file has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopEntry {
    /// App id, normally the `.desktop` file stem (e.g. `"firefox"`).
    pub id: String,
    /// Display name (exact `$LANG`/`$LANGUAGE` `Name[xx]` match wins, else
    /// plain `Name`, else the first variant).
    pub name: String,
    /// `GenericName`: what kind of application it is, if the file says.
    pub generic_name: Option<String>,
    /// Raw `Exec` value, field codes included. Kept verbatim for launch;
    /// use [`DesktopEntry::display_exec`] for a human-readable form.
    pub exec: String,
    /// Raw `Icon` value (theme name or absolute path), if there is any.
    pub icon: Option<String>,
    /// `Categories` (`;`-separated in the file).
    pub categories: Vec<String>,
    /// `Keywords` (`;`-separated in the file).
    pub keywords: Vec<String>,
    /// Parsed `NoDisplay` value.
    pub nodisplay: bool,
    /// Parsed `Hidden` value: the entry is to count as deleted.
    pub hidden: bool,
    /// Parsed `OnlyShowIn` list (`;`-separated in the file).
    pub only_show_in: Vec<String>,
    /// Parsed `NotShowIn` list (`;`-separated in the file).
    pub not_show_in: Vec<String>,
    /// `StartupWMClass`: the app id this app's windows report, when it is not
    /// the desktop file id.
    pub wm_class: Option<String>,
    /// Parsed `Terminal` value.
    pub terminal: bool,
    /// `TryExec`: the program that must be installed for this entry to work.
    pub try_exec: Option<String>,
    /// Whether the `Type` is `Application`, or there is none.
    pub application: bool,
    /// `MimeType` (`;`-separated in the file).
    pub mime_types: Vec<String>,
    /// `X-GNOME-Autostart-enabled`, if it is there.
    pub autostart: Option<bool>,
    /// What `icon` stands for, once the launcher has resolved it.
    pub image: Option<AppIcon>,
}

/// Field codes stripped for display (kept raw in [`DesktopEntry::exec`]).
const DISPLAY_STRIP_CODES: &[char] = &['f', 'F', 'u', 'U', 'i', 'c', 'k'];

impl DesktopEntry {
    /// Human-readable `Exec`: field codes removed wherever they occur,
    /// `%%` unescaped to a literal `%`, remaining whitespace collapsed to
    /// single spaces.
    ///
    /// Rule: every `%x` with `x` in [`DISPLAY_STRIP_CODES`] is dropped
    /// whether standalone (`"foo %f bar"` → `"foo bar"`) or embedded
    /// (`"foo%fbar"` → `"foobar"`); `%%` becomes a literal `%` (`"%%f"`
    /// → `"%f"`); any other `%x` sequence and a lone `%` are kept
    /// verbatim. The scan pushes `%` for `%%` inline, so a literal
    /// placeholder-looking char (e.g. U+E000) in the input passes through
    /// untouched instead of being rewritten.
    pub fn display_exec(&self) -> String {
        // Single pass, no placeholder: `%%` pushes a literal `%` inline,
        // so `"%%f"` reads as an escaped percent plus `f`, never as a
        // field code — and input that happens to contain U+E000 is kept
        // verbatim.
        let mut out = String::with_capacity(self.exec.len());
        let mut chars = self.exec.chars().peekable();
        while let Some(c) = chars.next() {
            if c != '%' {
                out.push(c);
                continue;
            }
            match chars.peek() {
                Some('%') => {
                    chars.next();
                    out.push('%');
                }
                Some(next) if DISPLAY_STRIP_CODES.contains(next) => {
                    chars.next();
                }
                _ => out.push('%'),
            }
        }
        out.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// First whitespace-separated token of the display `Exec`, reduced to its
    /// file-name portion (e.g. `"/usr/bin/foo --bar"` → `"foo"`).
    /// Empty when there is no `Exec`.
    pub fn exec_basename(&self) -> String {
        self.display_exec()
            .split_whitespace()
            .next()
            .unwrap_or("")
            .rsplit('/')
            .next()
            .unwrap_or("")
            .to_string()
    }

    /// Whether the Start menu lists this entry: it is an application with a
    /// name and a program ([`parse_entry`]'s condition) and visible here.
    #[must_use]
    pub fn shown(&self) -> bool {
        self.is_complete() && self.visible_in(SHOW_IN_ENV)
    }

    fn is_complete(&self) -> bool {
        !self.name.is_empty() && !self.exec.is_empty()
    }

    /// Visibility of this entry in the desktop named `env`
    /// (e.g. `"icedtea"`): false when `NoDisplay` or `Hidden`, when it is no
    /// application, or when it is not [for](Self::is_for) `env`.
    pub fn visible_in(&self, env: &str) -> bool {
        !self.nodisplay && !self.hidden && self.application && self.is_for(env)
    }

    /// Whether `OnlyShowIn` and `NotShowIn` have this entry in the desktop
    /// named `env`.
    #[must_use]
    pub fn is_for(&self, env: &str) -> bool {
        if !self.only_show_in.is_empty() && !self.only_show_in.iter().any(|e| e == env) {
            return false;
        }
        if self.not_show_in.iter().any(|e| e == env) {
            return false;
        }
        true
    }

    /// How its `Exec` takes files, if it does.
    #[must_use]
    pub fn takes(&self) -> Option<exec::Takes> {
        exec::Exec::parse(&self.exec)?.takes()
    }

    /// Whether the compositor opens files with this one: it is installed, for this desktop, and its
    /// `Exec` has a place for them. The menu may well leave it out.
    #[must_use]
    pub fn opens_files(&self) -> bool {
        let is_ours = self.application && !self.hidden && self.is_complete();
        is_ours && self.is_for(SHOW_IN_ENV) && self.takes().is_some() && self.launchable()
    }

    /// Whether the compositor launches this entry, given that it is
    /// [shown](Self::shown): its id is a [plain](is_plain_id) one and its
    /// `TryExec` is installed. Looks for that on disk, so ask when it matters,
    /// not for every row.
    #[must_use]
    pub fn launchable(&self) -> bool {
        is_plain_id(&self.id) && self.try_exec.as_deref().is_none_or(try_exec_resolves)
    }
}

/// Whether `id` can be a launchable app's: a file name, so that it names no file
/// outside the application dirs, and one that can be shown in a line. Not every
/// app keeps to the characters the specification has: `Notepad++`, `My App`.
#[must_use]
pub fn is_plain_id(id: &str) -> bool {
    (1..=255).contains(&id.len())
        && id != "."
        && id != ".."
        && !id.chars().any(|c| c == '/' || c.is_control())
}

/// Whether a `TryExec` value names an executable: at that path when it has a
/// `/`, else on `PATH`. An empty value constrains nothing.
#[must_use]
pub fn try_exec_resolves(program: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let executable = |path: &Path| {
        std::fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    };
    if program.is_empty() {
        return true;
    }
    if program.contains('/') {
        return executable(Path::new(program));
    }
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|dir| executable(&dir.join(program)))
    })
}

/// Parse one `.desktop` file's text. Returns `None` when there is no
/// `[Desktop Entry]` group or when `Name`/`Exec` is missing or empty.
/// The id is left empty; use [`parse_entry_with_id`] when it is known.
pub fn parse_entry(text: &str) -> Option<DesktopEntry> {
    parse_entry_with_id("", text)
}

/// Parse one `.desktop` file's text with an explicit app id, using the
/// process locale (`LANGUAGE`, `LC_ALL`, `LC_MESSAGES`, `LANG`) for localized
/// `Name` selection.
pub fn parse_entry_with_id(id: &str, text: &str) -> Option<DesktopEntry> {
    parse_entry_with_id_and_locale(id, text, locale_from_env().as_ref())
}

/// Parse one `.desktop` file's text with an explicit app id and an explicit
/// locale (hermetic: no environment reads — tests pass the locale in).
///
/// Localized-name rule: the first `Name[$candidate]` with an exact match
/// wins, where the candidates are `$LANG` (full value, then without the
/// codeset/modifier suffix, then the bare language) followed by each
/// colon-separated `$LANGUAGE` entry in order; with no exact match the plain
/// `Name` is used, and only without one the first `Name[xx]` in file order.
pub fn parse_entry_with_id_and_locale(
    id: &str,
    text: &str,
    locale: Option<&Locale>,
) -> Option<DesktopEntry> {
    parse_any(id, text, locale).filter(DesktopEntry::is_complete)
}

/// [`parse_entry_with_id_and_locale`], but an entry without a `Name` or `Exec`
/// has an empty one.
fn parse_any(id: &str, text: &str, locale: Option<&Locale>) -> Option<DesktopEntry> {
    let mut in_entry_group = false;
    let mut seen_entry_group = false;
    // Every `Name[locale]` variant in file order: (locale, value).
    let mut locale_names: Vec<(String, String)> = Vec::new();
    // First occurrence of each plain key wins.
    let mut values: HashMap<String, String> = HashMap::new();

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_entry_group = line == "[Desktop Entry]";
            seen_entry_group = seen_entry_group || in_entry_group;
            continue;
        }
        if !in_entry_group {
            continue;
        }
        let (raw_key, value) = match line.split_once('=') {
            Some(pair) => pair,
            None => continue,
        };
        let key = raw_key.trim();
        let value = value.trim();
        if let Some(base) = localized_base(key) {
            if base == "Name"
                && let Some(tag) = localized_tag(key)
                && !value.is_empty()
            {
                locale_names.push((tag.to_string(), value.to_string()));
            }
            continue;
        }
        values
            .entry(key.to_string())
            .or_insert_with(|| value.to_string());
    }

    if !seen_entry_group {
        return None;
    }
    let name = select_locale_name(&locale_names, locale)
        .or_else(|| values.get("Name").filter(|name| !name.is_empty()).cloned())
        .or_else(|| locale_names.first().map(|(_, name)| name.clone()))
        .unwrap_or_default();
    let exec = values.get("Exec").cloned().unwrap_or_default();
    let icon = values.get("Icon").filter(|icon| !icon.is_empty()).cloned();
    let categories = values
        .get("Categories")
        .map(|value| split_list(value))
        .unwrap_or_default();
    let keywords = values
        .get("Keywords")
        .map(|value| split_list(value))
        .unwrap_or_default();
    let nodisplay = values
        .get("NoDisplay")
        .map(|value| value.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let hidden = values
        .get("Hidden")
        .is_some_and(|value| value.eq_ignore_ascii_case("true"));
    let only_show_in = values
        .get("OnlyShowIn")
        .map(|value| split_list(value))
        .unwrap_or_default();
    let not_show_in = values
        .get("NotShowIn")
        .map(|value| split_list(value))
        .unwrap_or_default();

    Some(DesktopEntry {
        id: id.to_string(),
        name,
        generic_name: values
            .get("GenericName")
            .filter(|name| !name.is_empty())
            .cloned(),
        exec,
        icon,
        categories,
        keywords,
        nodisplay,
        hidden,
        only_show_in,
        not_show_in,
        wm_class: values
            .get("StartupWMClass")
            .filter(|class| !class.is_empty())
            .cloned(),
        terminal: values
            .get("Terminal")
            .is_some_and(|value| value.eq_ignore_ascii_case("true")),
        try_exec: values.get("TryExec").cloned(),
        application: values.get("Type").is_none_or(|kind| kind == "Application"),
        mime_types: values
            .get("MimeType")
            .map(|value| split_list(value))
            .unwrap_or_default(),
        autostart: values
            .get("X-GNOME-Autostart-enabled")
            .map(|value| !value.eq_ignore_ascii_case("false")),
        image: None,
    })
}

/// If `key` has the localized `Base[locale]` form, return the base name.
fn localized_base(key: &str) -> Option<&str> {
    let localized = key.strip_suffix(']')?;
    let open = localized.find('[')?;
    Some(&localized[..open])
}

/// If `key` has the localized `Base[locale]` form, return the locale tag.
fn localized_tag(key: &str) -> Option<&str> {
    let localized = key.strip_suffix(']')?;
    let open = localized.find('[')?;
    Some(&localized[open + 1..])
}

/// The process locale for localized-`Name` selection: that of messages, and the
/// colon-separated `$LANGUAGE` list, which comes before it, empty parts dropped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Locale {
    /// The first of `$LC_ALL`, `$LC_MESSAGES` and `$LANG` that is set (e.g.
    /// `"de_DE.UTF-8"`).
    pub lang: Option<String>,
    /// `$LANGUAGE` entries in priority order (e.g. `["de", "fr"]`).
    pub language: Vec<String>,
}

/// Read the process locale from the environment.
fn locale_from_env() -> Option<Locale> {
    locale_from(|name| std::env::var(name).ok())
}

/// [`locale_from_env`], where `var` has the environment.
fn locale_from(var: impl Fn(&str) -> Option<String>) -> Option<Locale> {
    let set = |name: &str| var(name).filter(|value| !value.is_empty());
    let lang = ["LC_ALL", "LC_MESSAGES", "LANG"].into_iter().find_map(set);
    // Who asks for no translation gets none, as from gettext.
    let untranslated = matches!(lang.as_deref(), Some("C" | "POSIX"));
    let language: Vec<String> = set("LANGUAGE")
        .filter(|_| !untranslated)
        .map(|v| {
            v.split(':')
                .filter(|part| !part.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if lang.is_none() && language.is_empty() {
        return None;
    }
    Some(Locale { lang, language })
}

/// Candidate tags for one locale: the full value (`"sr_RS.UTF-8@latin"`), and
/// then what the Desktop Entry spec has, in its order: `"sr_RS@latin"`,
/// `"sr_RS"`, `"sr@latin"` and `"sr"`.
fn lang_candidates(lang: &str) -> Vec<String> {
    let (rest, modifier) = lang.split_once('@').unwrap_or((lang, ""));
    let country = rest.split('.').next().unwrap_or(rest);
    let bare = country.split('_').next().unwrap_or(country);
    let mut out = vec![lang.to_owned()];
    for name in [country, bare] {
        if !modifier.is_empty() {
            out.push(format!("{name}@{modifier}"));
        }
        out.push(name.to_owned());
    }
    out
}

/// The first of the `Name[locale]` variants that `locale` has a use for.
fn select_locale_name(variants: &[(String, String)], locale: Option<&Locale>) -> Option<String> {
    let locale = locale?;
    let wanted = locale.language.iter().chain(&locale.lang);
    let mut candidates = wanted.flat_map(|lang| lang_candidates(lang));
    candidates.find_map(|candidate| {
        let (_, name) = variants.iter().find(|(tag, _)| *tag == candidate)?;
        Some(name.clone())
    })
}

/// Split a `;`-separated desktop list value, dropping empties.
fn split_list(value: &str) -> Vec<String> {
    value
        .split(';')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(ToString::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mutation check: leave out a variable, or have two in another order, or
    /// `LANGUAGE` count in the C locale.
    #[test]
    fn names_are_in_the_language_of_messages() {
        let name = |vars: &[(&str, &str)]| {
            let var = |name: &str| {
                let found = vars.iter().find(|(var, _)| *var == name);
                found.map(|(_, value)| (*value).to_owned())
            };
            let text = "[Desktop Entry]\nName=Files\nName[de]=Dateien\nName[fr]=Fichiers\n\
                        Name[it]=File\nExec=files\n";
            let locale = locale_from(var);
            let entry = parse_entry_with_id_and_locale("files", text, locale.as_ref());
            entry.expect("an entry").name
        };
        let (english, german) = (("LANG", "en_US.UTF-8"), ("LC_MESSAGES", "de_DE.UTF-8"));
        assert_eq!(name(&[]), "Files");
        assert_eq!(name(&[english]), "Files");
        assert_eq!(name(&[english, german]), "Dateien");
        assert_eq!(name(&[english, german, ("LC_ALL", "it_IT")]), "File");
        assert_eq!(name(&[german, ("LC_ALL", "")]), "Dateien");
        assert_eq!(name(&[german, ("LANGUAGE", "fr")]), "Fichiers");
        assert_eq!(name(&[german, ("LANGUAGE", "xx:fr_CH")]), "Fichiers");
        assert_eq!(name(&[("LC_ALL", "C"), ("LANGUAGE", "fr")]), "Files");
    }

    /// Mutation check: leave out either form that has the modifier, or have it
    /// after the one without.
    #[test]
    fn a_name_can_be_in_a_variant_of_a_language() {
        let name = |lang: &str, tags: &[&str]| {
            let names = tags.iter().map(|tag| format!("Name[{tag}]={tag}\n"));
            let names: String = names.collect();
            let text = format!("[Desktop Entry]\nName=plain\n{names}Exec=x\n");
            let locale = Locale {
                lang: Some(lang.to_owned()),
                language: Vec::new(),
            };
            let entry = parse_entry_with_id_and_locale("x", &text, Some(&locale));
            entry.expect("an entry").name
        };
        let mut tags = vec!["sr", "sr@latin", "sr_RS", "sr_RS@latin"];
        while let Some(&best) = tags.last() {
            assert_eq!(name("sr_RS.UTF-8@latin", &tags), best);
            tags.pop();
        }
        assert_eq!(name("ca@valencia", &["ca", "ca@valencia"]), "ca@valencia");
        assert_eq!(name("sr_RS.UTF-8", &["sr@latin"]), "plain");
    }

    /// Mutation check: take a relative dir, or leave out a default.
    #[test]
    fn the_data_dirs_are_xdgs() {
        let dirs = |home: Option<&str>, own: Option<&str>, shared: Option<&str>| {
            let [home, own, shared] = [home, own, shared].map(|var| var.map(OsString::from));
            let dirs = data_dirs_from(home, own, shared).into_iter();
            dirs.map(|dir| dir.display().to_string())
                .collect::<Vec<_>>()
        };
        let default = ["/home/me/.local/share", "/usr/local/share", "/usr/share"];
        assert_eq!(dirs(Some("/home/me"), None, None), default);
        assert_eq!(dirs(Some("/home/me"), Some("data"), Some("")), default);
        assert_eq!(dirs(None, None, None), default[1..]);
        assert_eq!(
            dirs(
                Some("/home/me"),
                Some("/data"),
                Some("/a:b:/data::/usr/share:/a")
            ),
            ["/data", "/a", "/usr/share"]
        );
    }

    /// Flatpak's `exports/share/applications` has links, by way of others, to
    /// what its apps come with.
    ///
    /// Mutation check: refuse every link, or follow every one.
    #[test]
    fn an_app_that_flatpak_exports_is_found() {
        let root = tempfile::tempdir().expect("tempdir");
        let app = root.path().join("app/org.example.App");
        let exported = "x86_64/stable/abc/export/share/applications";
        let real = app.join(exported);
        std::fs::create_dir_all(&real).expect("a dir");
        let file = real.join("org.example.App.desktop");
        std::fs::write(&file, "[Desktop Entry]\nName=App\nExec=flatpak run x\n").expect("written");
        let link = |to: &str, from: PathBuf| std::os::unix::fs::symlink(to, from).expect("a link");
        link("x86_64/stable", app.join("current"));
        link("abc", app.join("x86_64/stable/active"));
        let dir = root.path().join("exports/share/applications");
        std::fs::create_dir_all(&dir).expect("a dir");
        link(
            "../../../app/org.example.App/current/active/export/share/applications/org.example.App.desktop",
            dir.join("org.example.App.desktop"),
        );
        let may_write = |mode| {
            let mode = std::os::unix::fs::PermissionsExt::from_mode(mode);
            std::fs::set_permissions(&file, mode).expect("a mode");
        };
        may_write(0o644);
        let dirs = [dir];
        let names = |found: Vec<DesktopEntry>| found.into_iter().map(|app| app.name);
        assert_eq!(names(scan(&dirs)).collect::<Vec<_>>(), ["App"]);
        let (_, found) = find("org.example.App", &dirs).expect("launched by its id");
        assert_eq!(found.exec, "flatpak run x");
        // The rule for a link is the same in every dir.
        may_write(0o646);
        assert!(scan(&dirs).is_empty() && find("org.example.App", &dirs).is_none());
    }

    /// Mutation check: go by the time a file was modified alone, or leave out
    /// that of its last change.
    #[test]
    fn a_file_with_the_same_time_is_told_from_the_one_before() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("a.desktop");
        let write = |to: &Path, text: &str| {
            std::fs::write(to, text).expect("written");
            let file = File::options().write(true).open(to).expect("opened");
            let then = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1);
            file.set_modified(then).expect("a time");
        };
        assert_eq!(stamp(&path), None);
        write(&path, "one");
        let first = stamp(&path);
        assert!(first.is_some() && first == stamp(&path));
        let new = dir.path().join("new");
        write(&new, "two");
        std::fs::rename(&new, &path).expect("moved");
        let second = stamp(&path);
        assert_ne!(first, second, "another file in its place");
        // The clock that this is told by moves in steps.
        std::thread::sleep(std::time::Duration::from_millis(30));
        write(&path, "six");
        assert_ne!(second, stamp(&path), "the same file, written again");
    }

    // Mutation check: drop any of the conditions.
    #[test]
    fn a_link_is_followed_to_what_only_its_maker_or_root_can_write() {
        let me = (1000, 1000);
        let private = |group| group == 1000;
        for (file, mode, follow) in [
            (me, 0o100_644, true),
            (me, 0o100_664, true),
            (me, 0o100_646, false),
            ((0, 0), 0o100_644, true),
            ((0, 0), 0o100_664, true),
            // A group others may be in.
            ((1000, 100), 0o100_644, true),
            ((1000, 100), 0o100_664, false),
            ((1001, 1000), 0o100_644, false),
        ] {
            let followed = only_theirs(1000, file, mode, private);
            assert_eq!(followed, follow, "{file:?} {mode:o}");
        }
        // Root's link gives root's trust to nobody.
        assert!(!only_theirs(0, me, 0o100_644, private));
    }

    // Mutation check: drop any of the conditions.
    #[test]
    fn a_group_is_private_when_nobody_else_is_in_it() {
        let passwd = "root:x:0:0::/root:/bin/sh\nann:x:1000:1000::/home/ann:/bin/sh\n\
                      bob:x:1001:1001::/home/bob:/bin/sh\ncat:x:1002:100::/home/cat:/bin/sh\n\
                      dan:x:1003:100::/home/dan:/bin/sh\n+\n";
        let groups = "root:x:0:\nann:x:1000:\nbob:x:1001:bob,ann\nusers:x:100:\n\
                      wheel:x:10:ann\n+\n";
        let private = |user, group| is_private_group(passwd, groups, user, group);
        assert!(private(1000, 1000));
        assert!(!private(1001, 1001), "another is a member");
        assert!(!private(1002, 100), "another has it as their own");
        assert!(!private(1000, 1001), "it is another's");
        assert!(!private(1000, 10), "it is not their primary one");
        assert!(!private(1000, 4242), "unknown");
        let own = groups.replace("ann:x:1000:", "ann:x:1000:ann");
        assert!(is_private_group(passwd, &own, 1000, 1000));
        let twice = format!("{groups}also:x:1000:bob\n");
        assert!(!is_private_group(passwd, &twice, 1000, 1000));
        assert!(!is_private_group(passwd, "", 1000, 1000));
        assert!(!is_private_group("", groups, 1000, 1000));
    }

    /// The specification's ids: `kde/foo.desktop` is `kde-foo`, whoever asks.
    ///
    /// Mutation check: have the files of a dir after those below it, or `places`
    /// in another order; follow a link to a dir; leave out the depth or `..`.
    #[test]
    fn an_app_can_be_in_a_dir_below() {
        let root = tempfile::tempdir().expect("tempdir");
        let dirs = ["own", "shared"].map(|dir| root.path().join(dir));
        let add = |path: &str| {
            let path = root.path().join(path);
            std::fs::create_dir_all(path.parent().expect("a dir")).expect("made");
            let text = format!("[Desktop Entry]\nName={}\nExec=x\n", path.display());
            std::fs::write(path, text).expect("written");
        };
        for path in [
            "own/z.desktop",
            "own/kde/foo.desktop",
            "own/a/b-c.desktop",
            "own/a-b/c.desktop",
            "own/a/b/c.desktop",
            "own/1/2/3/4/deep.desktop",
            "own/1/2/3/4/5/deeper.desktop",
            "shared/kde-foo.desktop",
            "shared/kde/foo.desktop",
            "shared/kde/bar.desktop",
            "elsewhere/app.desktop",
            "out.desktop",
        ] {
            add(path);
        }
        let link = |to: &str, from: &str| {
            std::os::unix::fs::symlink(root.path().join(to), root.path().join(from)).expect("link");
        };
        link("elsewhere", "own/linked");
        link("own", "own/kde/again");

        let found = scan(&dirs);
        let name = |path: &str| root.path().join(path).display().to_string();
        let ids: Vec<_> = found.iter().map(|app| (&*app.id, &*app.name)).collect();
        let expected = [
            ("z", name("own/z.desktop")),
            ("1-2-3-4-deep", name("own/1/2/3/4/deep.desktop")),
            ("a-b-c", name("own/a/b-c.desktop")),
            ("kde-foo", name("own/kde/foo.desktop")),
            ("kde-bar", name("shared/kde/bar.desktop")),
        ];
        assert_eq!(ids, expected.each_ref().map(|(id, name)| (*id, &**name)));
        for app in &found {
            let (_, same) = find(&app.id, &dirs).expect("found by its id");
            assert_eq!(same.name, app.name);
        }
        let shared = find("kde-foo", &dirs[1..]).expect("found").1;
        assert_eq!(shared.name, name("shared/kde-foo.desktop"), "the nearest");
        for id in ["linked-app", "..-out", "1-2-3-4-5-deeper", "kde-again-z"] {
            assert!(find(id, &dirs).is_none(), "{id}");
        }
        let started = scan_autostart(&dirs, None);
        assert_eq!(started.len(), 2, "z and the one of shared");
        let before = fingerprint(&dirs);
        add("shared/kde/new.desktop");
        assert_ne!(fingerprint(&dirs), before);
    }

    // Mutation check: drop the check for a slash in `find`.
    #[test]
    fn an_app_is_only_found_within_the_dirs() {
        let root = tempfile::tempdir().expect("temp dir");
        let dir = root.path().join("applications");
        std::fs::create_dir(&dir).expect("applications dir");
        for path in [root.path().join("out.desktop"), dir.join("in.desktop")] {
            std::fs::write(path, "[Desktop Entry]\nName=App\nExec=app\n").expect("entry");
        }
        let dirs = [dir];
        assert!(find("in", &dirs).is_some());
        assert!(find("../out", &dirs).is_none());
    }

    #[test]
    fn a_plain_id_is_a_file_name() {
        for id in [
            "foot",
            "org.gnome.Nautilus",
            "Notepad++",
            "My App",
            "\u{e9}",
            &"a".repeat(255),
        ] {
            assert!(is_plain_id(id), "{id}");
        }
        for id in [
            "",
            ".",
            "..",
            "../x",
            "a/b",
            "a\nb",
            "a\0b",
            &"a".repeat(256),
        ] {
            assert!(!is_plain_id(id), "{id}");
        }
    }
}
