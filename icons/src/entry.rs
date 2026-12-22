//! `.desktop` entry model, file parser, and which of an app's entries counts:
//! the Start menu, the taskbar and the app icons ([`crate::desktop`]) all take
//! them from here.
//!
//! Every malformed input yields `None` (total parse, never panics), and every
//! read is bounded: a hostile or huge file costs a skipped entry, not memory.
//!
//! Accepted keys inside the `[Desktop Entry]` group: `Name`, `Name[xx]`
//! (an exact `$LANG`/`$LANGUAGE` match wins, else the first variant, else
//! plain `Name`), `Exec`, `Icon`,
//! `Categories`, `Keywords`, `NoDisplay`, `Hidden`, `OnlyShowIn`, `NotShowIn`,
//! `StartupWMClass`, `Terminal`, `TryExec`.
//! Everything else (including `Type`) is ignored leniently: an entry with a
//! non-empty `Name` and `Exec` parses regardless of `Type`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::desktop::AppIcon;

/// Desktop name this session shows up as for `OnlyShowIn`/`NotShowIn`.
// SYNC: mirrored in compositor/src/state.rs; launcher_parity test is the sync gate.
pub const SHOW_IN_ENV: &str = "icedtea";

/// The most bytes read from one `.desktop` file. Real entries are a few KiB,
/// even with every translation.
const MAX_ENTRY_BYTES: u64 = 256 * 1024;

/// The most `.desktop` files looked at across all dirs.
pub(crate) const MAX_ENTRIES: usize = 8192;

/// The application dirs the Start menu lists, and so the ones the compositor
/// launches from, in precedence order: the user's, then the system's.
#[must_use]
pub fn launch_dirs() -> Vec<PathBuf> {
    let user = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("~"))
        .join(".local/share/applications");
    vec![user, PathBuf::from("/usr/share/applications")]
}

/// Every `*.desktop` path under `dirs`, in dir order and by name within one.
/// Unreadable dirs are skipped, never fatal.
#[must_use]
pub fn desktop_paths(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "desktop"))
            .collect();
        paths.sort();
        out.append(&mut paths);
    }
    out.truncate(MAX_ENTRIES);
    out
}

/// Every app under `dirs`, once each, in the order they are found, by the copy
/// that [counts](counting) where several dirs have one.
#[must_use]
pub fn scan(dirs: &[PathBuf]) -> Vec<DesktopEntry> {
    let mut apps: Vec<(String, Vec<PathBuf>)> = Vec::new();
    let mut at: HashMap<String, usize> = HashMap::new();
    for path in desktop_paths(dirs) {
        let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let at = *at.entry(id.to_owned()).or_insert_with(|| {
            apps.push((id.to_owned(), Vec::new()));
            apps.len() - 1
        });
        apps[at].1.push(path);
    }
    apps.into_iter()
        .filter_map(|(id, paths)| Some(counting(&id, paths)?.1))
        .collect()
}

/// The file and entry of the app `id` under `dirs`: the copy [`scan`] has.
#[must_use]
pub fn find(id: &str, dirs: &[PathBuf]) -> Option<(PathBuf, DesktopEntry)> {
    if id.contains('/') {
        return None;
    }
    let file = format!("{id}.desktop");
    counting(id, dirs.iter().map(|dir| dir.join(&file)))
}

/// Which of the copies of the app `id`'s entry counts, given their paths in
/// the order of their dirs: the first that [claims](DesktopEntry::claims) the
/// id, whether this desktop shows it or not. The user's copy is thereby the
/// last word, also when all it does is hide the app. `Hidden=true` means the
/// app is deleted, so then there is none.
///
/// Where no copy claims the id, the first that can be read stands for it: the
/// app cannot be launched, but it may have windows.
// SYNC: `lookup_app_exec` in compositor/src/state.rs has the same rule; the
// launcher_parity test is the sync gate.
fn counting(id: &str, paths: impl IntoIterator<Item = PathBuf>) -> Option<(PathBuf, DesktopEntry)> {
    let mut first = None;
    for path in paths {
        let Some(entry) = read_entry(id, &path) else {
            continue;
        };
        if entry.claims() {
            return (!entry.hidden).then_some((path, entry));
        }
        first.get_or_insert((path, entry));
    }
    first
}

/// Read and parse one `.desktop` file, which may lack what a launchable one
/// needs ([`DesktopEntry::shown`]).
#[must_use]
pub fn read_entry(id: &str, path: &Path) -> Option<DesktopEntry> {
    use std::io::Read;
    // Before it is opened: opening a pipe waits for its other end.
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_ENTRY_BYTES)
        .read_to_string(&mut text)
        .ok()?;
    let mut entry = parse_any(id, &text, locale_from_env().as_ref())?;
    entry.symlink = path.is_symlink();
    Some(entry)
}

/// An application, as its `.desktop` file has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopEntry {
    /// App id, normally the `.desktop` file stem (e.g. `"firefox"`).
    pub id: String,
    /// Display name (exact `$LANG`/`$LANGUAGE` `Name[xx]` match wins, else
    /// the first variant, else plain `Name`).
    pub name: String,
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
    /// Whether the file is a symlink; the text cannot say, so whoever reads
    /// the file sets it.
    pub symlink: bool,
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

    /// Whether the Start menu lists this entry: it has a name and a program
    /// ([`parse_entry`]'s condition) and is visible here.
    #[must_use]
    pub fn shown(&self) -> bool {
        self.is_complete() && self.visible_in(SHOW_IN_ENV)
    }

    fn is_complete(&self) -> bool {
        !self.name.is_empty() && !self.exec.is_empty()
    }

    /// Whether copies of this entry in later dirs are to be ignored: it says
    /// all there is to say, or that the app is not to be seen, which needs no
    /// name or program. Not when it is a symlink, which is never launched
    /// from.
    fn claims(&self) -> bool {
        !self.symlink && (self.is_complete() || self.hidden || self.nodisplay)
    }

    /// Visibility of this entry in the desktop named `env`
    /// (e.g. `"icedtea"`): false when `NoDisplay` or `Hidden`, when a non-empty
    /// `OnlyShowIn` omits `env`, or when `NotShowIn` contains `env`.
    pub fn visible_in(&self, env: &str) -> bool {
        if self.nodisplay || self.hidden {
            return false;
        }
        if !self.only_show_in.is_empty() && !self.only_show_in.iter().any(|e| e == env) {
            return false;
        }
        if self.not_show_in.iter().any(|e| e == env) {
            return false;
        }
        true
    }

    /// Whether the compositor would launch this entry. It refuses more than
    /// [`visible_in`](Self::visible_in) hides: programs that are not
    /// installed, symlinked files, and ids that are not plain file
    /// names. Looks for `TryExec` on disk, so ask when it matters, not for
    /// every row.
    // SYNC: mirrors `parse_desktop_exec` and `lookup_app_exec` in
    // compositor/src/state.rs; the launcher_parity test is the sync gate.
    pub fn launchable(&self) -> bool {
        let plain_id = !self.id.is_empty()
            && self.id.len() <= 255
            && self.id != "."
            && self.id != ".."
            && self
                .id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        plain_id && !self.symlink && self.try_exec.as_deref().is_none_or(try_exec_resolves)
    }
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
/// process locale (`LANG`/`LANGUAGE`) for localized `Name` selection.
pub fn parse_entry_with_id(id: &str, text: &str) -> Option<DesktopEntry> {
    parse_entry_with_id_and_locale(id, text, locale_from_env().as_ref())
}

/// Parse one `.desktop` file's text with an explicit app id and an explicit
/// locale (hermetic: no environment reads — tests pass the locale in).
///
/// Localized-name rule: the first `Name[$candidate]` with an exact match
/// wins, where the candidates are `$LANG` (full value, then without the
/// codeset/modifier suffix, then the bare language) followed by each
/// colon-separated `$LANGUAGE` entry in order; with no exact match the
/// first `Name[xx]` variant in file order wins; with no variant at all the
/// plain `Name` is used.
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
        .or_else(|| values.get("Name").cloned())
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
        symlink: false,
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

/// The process locale for localized-`Name` selection: `$LANG` plus the
/// colon-separated `$LANGUAGE` list, empty parts dropped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Locale {
    /// Raw `$LANG` value (e.g. `"de_DE.UTF-8"`).
    pub lang: Option<String>,
    /// `$LANGUAGE` entries in priority order (e.g. `["de", "fr"]`).
    pub language: Vec<String>,
}

/// Read the process locale from the environment.
fn locale_from_env() -> Option<Locale> {
    let lang = std::env::var("LANG").ok().filter(|v| !v.is_empty());
    let language: Vec<String> = std::env::var("LANGUAGE")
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

/// Candidate tags for one `$LANG` value, most specific first: the full
/// value (`"de_DE.UTF-8"`), without the codeset/modifier (`"de_DE"`),
/// then the bare language (`"de"`).
fn lang_candidates(lang: &str) -> Vec<&str> {
    let mut out = vec![lang];
    let without_modifier = lang.split('@').next().unwrap_or(lang);
    let without_codeset = without_modifier
        .split('.')
        .next()
        .unwrap_or(without_modifier);
    if without_codeset != lang {
        out.push(without_codeset);
    }
    let bare = without_codeset.split('_').next().unwrap_or(without_codeset);
    if bare != without_codeset {
        out.push(bare);
    }
    out
}

/// Pick the display name from the file-order `Name[locale]` variants:
/// first exact candidate match wins, else the first variant.
fn select_locale_name(variants: &[(String, String)], locale: Option<&Locale>) -> Option<String> {
    if let Some(locale) = locale {
        let mut candidates: Vec<&str> = Vec::new();
        if let Some(lang) = &locale.lang {
            candidates.extend(lang_candidates(lang));
        }
        candidates.extend(locale.language.iter().map(String::as_str));
        for candidate in candidates {
            if let Some(hit) = variants.iter().find(|(tag, _)| tag == candidate) {
                return Some(hit.1.clone());
            }
        }
    }
    variants.first().map(|(_, value)| value.clone())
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
