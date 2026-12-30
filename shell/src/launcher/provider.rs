//! The launcher's search-provider seam: one ranked list from many sources.
//!
//! Apps, files and settings each implement [`SearchProvider`] and return
//! [`SearchResult`]s; [`rank_results`] merges them with one deterministic
//! total order. The pure core keeps no I/O on the hot path: the files
//! provider is built once per open ([`FilesProvider::scan`] /
//! [`FilesProvider::from_recent_within`]) and `search` only reads the cached index.
//!
//! No Wayland and no D-Bus here: selecting a result is the view's job, and
//! the compositor spawn path is app-id-only (see the B1 spec's "Deferred
//! work").

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::{DesktopIndex, RecencyStore, entry_score, file_score, keyword_score, name_score};

pub use super::recent::parse_recent;

/// The settings app id the launcher asks the compositor to spawn. Mirrors
/// `settings/src/main.rs`'s `APP_ID` and the desktop file's stem.
pub use icedtea_contract::{SETTINGS_APP_ID, SETTINGS_PAGES};

/// Cap on files one [`FilesProvider`] holds (and can return). Keeps the
/// per-open scan bounded on a large home directory.
pub const MAX_FILE_RESULTS: usize = 200;

/// Cap on the entries looked at in one folder, or at the end of the recent list,
/// of which the newest [`MAX_FILE_RESULTS`] are kept.
pub const MAX_SCANNED: usize = 5000;

/// Cap on the bytes read from `recently-used.xbel`. The file is untrusted
/// (any process may write it), so the read is bounded: of a longer one the end
/// is read, where the new entries are.
pub const MAX_RECENT_BYTES: u64 = 4 * 1024 * 1024;

/// Which provider a result came from. Declaration order is the tie-rank
/// [`rank_results`] applies on an exact score/weight tie: apps, then
/// settings, then files.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProviderKind {
    /// A `.desktop` app from the index.
    App,
    /// A settings page.
    Settings,
    /// A file from a bounded user-dir/recent index.
    File,
}

/// One ranked search result, independent of the pane that renders it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchResult {
    /// The originating provider.
    pub kind: ProviderKind,
    /// Launch key: an app id, a settings page name, or an absolute file path.
    pub id: String,
    /// Display name.
    pub title: String,
    /// Secondary line (the exec, "Settings", the parent dir).
    pub subtitle: Option<String>,
    /// Matcher score (0..=600).
    pub score: u32,
    /// Tie weight: apps use [`RecencyStore::adaptive_score`]; files use
    /// newest-first rank; settings use 0.
    pub weight: u64,
}

/// A source of ranked search results.
pub trait SearchProvider {
    /// Which provider this is.
    fn kind(&self) -> ProviderKind;

    /// Results for `query`, unranked across providers. An empty query
    /// returns nothing: the launcher's own empty-query view is app-only.
    fn search(&self, query: &str) -> Vec<SearchResult>;
}

/// Merge and rank results from every provider: score desc, files last, weight desc,
/// kind tie-rank ([`ProviderKind`] order), case-insensitive title, id. The weight of
/// a file is not one that compares to an app's. The settings app comes after its pages of the same
/// score, however much it is used: it has their words among its own, and they say where.
pub fn rank_results(mut results: Vec<SearchResult>) -> Vec<SearchResult> {
    results.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then((a.kind == ProviderKind::File).cmp(&(b.kind == ProviderKind::File)))
            .then(b.weight.cmp(&a.weight))
            .then(a.kind.cmp(&b.kind))
            .then(a.title.to_lowercase().cmp(&b.title.to_lowercase()))
            .then(a.id.cmp(&b.id))
    });
    let is_settings = |it: &SearchResult| it.kind == ProviderKind::App && it.id == SETTINGS_APP_ID;
    if let Some(app) = results.iter().position(is_settings) {
        let score = results[app].score;
        let is_page = |it: &SearchResult| it.kind == ProviderKind::Settings && it.score == score;
        if let Some(last) = results.iter().rposition(is_page).filter(|last| *last > app) {
            // By whether it is one, in the order that there is otherwise.
            results[app..=last].sort_by_key(|it| !is_page(it));
        }
    }
    results
}

/// Apps from the `.desktop` index, scored by [`entry_score`] and weighted
/// by [`RecencyStore::adaptive_score`].
pub struct AppsProvider<'a> {
    /// The scanned app index.
    pub index: &'a DesktopIndex,
    /// Launch recency/frequency for the adaptive weight.
    pub recency: &'a RecencyStore,
}

impl SearchProvider for AppsProvider<'_> {
    fn kind(&self) -> ProviderKind {
        ProviderKind::App
    }

    fn search(&self, query: &str) -> Vec<SearchResult> {
        let normalized = query.trim().to_lowercase();
        if normalized.is_empty() {
            return Vec::new();
        }
        self.index
            .apps()
            .iter()
            .filter_map(|app| {
                let score = entry_score(app, &normalized);
                (score > 0).then(|| SearchResult {
                    kind: ProviderKind::App,
                    id: app.id.clone(),
                    title: app.name.clone(),
                    subtitle: Some(app.display_exec()),
                    score,
                    weight: self.recency.adaptive_score(&app.id),
                })
            })
            .collect()
    }
}

/// The settings pages, matched by title, by page name and keywords as an app is by its own, or by
/// the word "settings".
pub struct SettingsProvider;

impl SearchProvider for SettingsProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Settings
    }

    fn search(&self, query: &str) -> Vec<SearchResult> {
        let normalized = query.trim().to_lowercase();
        if normalized.is_empty() {
            return Vec::new();
        }
        let is_generic = "settings".contains(&normalized);
        SETTINGS_PAGES
            .iter()
            .filter_map(|page| {
                let words = page.keywords.iter().chain([&page.name]);
                let words = words.map(|word| keyword_score(word, &normalized));
                let title = name_score(&page.title.to_lowercase(), &normalized);
                let mut score = words.fold(title, u32::max);
                if score == 0 && is_generic {
                    score = 25;
                }
                (score > 0).then(|| SearchResult {
                    kind: ProviderKind::Settings,
                    id: page.name.to_string(),
                    title: page.title.to_string(),
                    subtitle: Some("Settings".to_string()),
                    score,
                    weight: 0,
                })
            })
            .collect()
    }
}

/// One file the provider can offer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    /// Absolute path.
    pub path: PathBuf,
    /// File name (last path component).
    pub name: String,
    /// Last modification time, when the platform reports one.
    pub modified: Option<SystemTime>,
}

/// A bounded, read-only index of files from the user's XDG dirs and the
/// recent-files list. `search` is pure over the cached entries.
#[derive(Debug, Clone, Default)]
pub struct FilesProvider {
    entries: Vec<FileEntry>,
}

impl FilesProvider {
    /// Index every regular, non-hidden file directly under `dirs`, newest
    /// first, capped at `limit`. Unreadable dirs and entries are skipped.
    ///
    /// No more than [`MAX_SCANNED`] of each dir are looked at, in the order of
    /// the disk: where there are more, the newest may be missed. Symlinks are
    /// rejected (only regular files whose dirent is not a link), so a link
    /// cannot smuggle an out-of-root target into the index. The final sort
    /// in [`FilesProvider::from_entries`] still orders and caps the result.
    pub fn scan(dirs: &[PathBuf], limit: usize) -> Self {
        let mut entries = Vec::new();
        for dir in dirs {
            let Ok(read) = std::fs::read_dir(dir) else {
                continue;
            };
            for dirent in read.flatten().take(MAX_SCANNED) {
                let path = dirent.path();
                let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
                    continue;
                };
                if name.starts_with('.') {
                    continue;
                }
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                if !meta.is_file() {
                    continue;
                }
                entries.push(FileEntry {
                    path,
                    name,
                    modified: meta.modified().ok(),
                });
            }
        }
        Self::from_entries(entries, limit)
    }

    /// Index the paths in a recent-files (`recently-used.xbel`) document,
    /// newest first, capped at `limit`.
    ///
    /// The document is untrusted input, so every candidate is confined to
    /// `$HOME`: hidden or `..` components, symlinks, non-regular files, and
    /// paths outside the home root are dropped. `root` is `home`, canonical. The disk is asked
    /// for nothing that is outside by its path, or below one of `hung`: it may be one that hangs.
    fn from_recent_within(
        xbel: &str,
        limit: usize,
        home: &Path,
        root: &Path,
        hung: &[PathBuf],
    ) -> Self {
        let in_home = |path: &Path| {
            let path = path.strip_prefix(home).or_else(|_| path.strip_prefix(root));
            path.ok().map(Path::to_path_buf)
        };
        let hung: Vec<_> = hung.iter().filter_map(|dir| in_home(dir)).collect();
        let is_asked = |path: PathBuf| !hung.iter().any(|dir| path.starts_with(dir));
        let entries = parse_recent(xbel, MAX_SCANNED)
            .into_iter()
            .filter(|path| in_home(path).is_some_and(is_asked))
            .filter_map(|path| file_entry_within(&path, root))
            .collect();
        Self::from_entries(entries, limit)
    }

    /// The files in `dirs`, capped. Only what is under `home`. Read-only; failures degrade to an
    /// empty provider.
    pub fn index(dirs: &[PathBuf], home: &Path) -> Self {
        let Ok(root) = std::fs::canonicalize(home) else {
            return Self::default();
        };
        let dirs = dirs.iter().filter_map(|dir| confined_to_home(dir, &root));
        Self::scan(&dirs.collect::<Vec<_>>(), MAX_FILE_RESULTS)
    }

    /// The same for those of the list at `recent`, wherever they are in `home` but below one of
    /// `hung`. Any other may be on a disk that hangs too, and this with it.
    pub fn recent(recent: &Path, home: &Path, hung: &[PathBuf]) -> Self {
        let (Ok(root), Ok(bytes)) = (
            std::fs::canonicalize(home),
            read_end(recent, MAX_RECENT_BYTES),
        ) else {
            return Self::default();
        };
        let xbel = String::from_utf8_lossy(&bytes);
        Self::from_recent_within(&xbel, MAX_FILE_RESULTS, home, &root, hung)
    }

    /// Dedupe by path (keeping the newest mtime), sort newest-mtime first
    /// (path breaks ties), cap.
    fn from_entries(entries: Vec<FileEntry>, limit: usize) -> Self {
        use std::collections::HashMap;
        let mut by_path: HashMap<PathBuf, FileEntry> = HashMap::new();
        for entry in entries {
            match by_path.get(&entry.path) {
                Some(existing) if existing.modified >= entry.modified => {}
                _ => {
                    by_path.insert(entry.path.clone(), entry);
                }
            }
        }
        let mut entries: Vec<FileEntry> = by_path.into_values().collect();
        entries.sort_by(|a, b| b.modified.cmp(&a.modified).then(a.path.cmp(&b.path)));
        entries.truncate(limit);
        Self { entries }
    }

    pub(super) fn merge(&mut self, other: Self) {
        let mut all = self.entries.clone();
        all.extend(other.entries);
        *self = Self::from_entries(all, MAX_FILE_RESULTS);
    }

    /// How many files are indexed.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when nothing is indexed.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl SearchProvider for FilesProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::File
    }

    fn search(&self, query: &str) -> Vec<SearchResult> {
        let normalized = query.trim().to_lowercase();
        if normalized.is_empty() {
            return Vec::new();
        }
        let total = self.entries.len();
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(rank, file)| {
                let mut score = file_score(&file.name.to_lowercase(), &normalized);
                let path = || file.path.to_string_lossy().to_lowercase();
                if score == 0 && path().contains(&normalized) {
                    score = 25;
                }
                (score > 0).then(|| SearchResult {
                    kind: ProviderKind::File,
                    id: file.path.to_string_lossy().into_owned(),
                    title: file.name.clone(),
                    subtitle: file.path.parent().map(|p| p.display().to_string()),
                    score,
                    weight: u64::try_from(total - rank).unwrap_or(u64::MAX),
                })
            })
            .collect()
    }
}

/// The real home directory, or `None` when `$HOME` is unset/empty. Never a
/// literal `~`: that is not a path the filesystem resolves.
pub(super) fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
}

/// A regular, non-hidden file at `path`, canonicalized and required to be
/// under `root`. `root` is expected canonical. Symlinks are rejected before
/// canonicalization resolves them.
fn file_entry_within(path: &Path, root: &Path) -> Option<FileEntry> {
    if path
        .components()
        .any(|component| component.as_os_str().to_string_lossy().starts_with('.'))
    {
        return None;
    }
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let canonical = std::fs::canonicalize(path).ok()?;
    if !canonical.starts_with(root) {
        return None;
    }
    let name = canonical.file_name()?.to_string_lossy().into_owned();
    Some(FileEntry {
        path: canonical,
        name,
        modified: meta.modified().ok(),
    })
}

/// Canonical `dir` iff it is a directory under `home` (itself canonical).
/// Keeps a rogue `XDG_*_DIR` (e.g. `/` or `/etc`) from indexing a whole
/// tree.
fn confined_to_home(dir: &Path, home: &Path) -> Option<PathBuf> {
    let canonical = std::fs::canonicalize(dir).ok()?;
    (canonical.is_dir() && canonical.starts_with(home)).then_some(canonical)
}

/// The end of the file at `path`, as anybody may have written it.
fn read_end(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    let mut file = open_file(path)?;
    let start = file.metadata()?.len().saturating_sub(limit);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Not a pipe, which would be waited for.
fn open_file(path: &Path) -> std::io::Result<std::fs::File> {
    if !std::fs::metadata(path)?.is_file() {
        return Err(std::io::Error::other("not a file"));
    }
    std::fs::File::open(path)
}

/// The recent-files document path: `$XDG_DATA_HOME/recently-used.xbel`,
/// falling back under the real home. An unset home degrades to a relative
/// path that simply fails to open.
pub fn default_recent_path() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| home_dir().unwrap_or_default().join(".local/share"))
        .join("recently-used.xbel")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn tmpdir() -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "icedtea-files-provider-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn files_scan_is_bounded_and_ignores_hidden_and_dirs() {
        let dir = tmpdir();
        for i in 0..5 {
            std::fs::write(dir.join(format!("file{i}.txt")), b"x").unwrap();
        }
        std::fs::write(dir.join(".hidden"), b"x").unwrap();
        std::fs::create_dir_all(dir.join("subdir")).unwrap();
        let provider = FilesProvider::scan(std::slice::from_ref(&dir), 3);
        assert_eq!(provider.len(), 3, "the limit caps the index");
        assert!(
            !provider
                .search("hidden")
                .iter()
                .any(|r| r.title == ".hidden"),
            "hidden files stay out"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn files_scan_rejects_symlinks_and_keeps_non_utf8_names() {
        use std::os::unix::ffi::OsStrExt;

        let dir = tmpdir();
        std::fs::write(dir.join("real.txt"), b"x").unwrap();
        std::os::unix::fs::symlink(dir.join("real.txt"), dir.join("link.txt")).unwrap();
        std::fs::write(dir.join(std::ffi::OsStr::from_bytes(b"bad\xff.txt")), b"x").unwrap();

        let provider = FilesProvider::scan(std::slice::from_ref(&dir), 10);
        assert!(
            provider.search("link").is_empty(),
            "a symlink is not a regular file"
        );
        assert!(
            provider
                .search("real")
                .iter()
                .any(|r| r.title == "real.txt"),
            "the real file survives"
        );
        assert!(
            provider
                .search("bad")
                .iter()
                .any(|r| r.title.contains("bad")),
            "a non-UTF8 name is kept via lossy conversion, not dropped"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// What the user has changed last is found, in whichever folder, and wherever it is in the
    /// recent list.
    // Mutation check: stop at `limit` files, or parse no more of the list.
    #[test]
    fn the_newest_files_of_all_are_kept() {
        let dir = tmpdir();
        let (one, two) = (dir.join("one"), dir.join("two"));
        let write = |path: &Path, age: u64| {
            let file = std::fs::File::create(path).unwrap();
            let time = SystemTime::now() - std::time::Duration::from_secs(age);
            file.set_modified(time).unwrap();
        };
        for folder in [&one, &two] {
            std::fs::create_dir(folder).unwrap();
        }
        let mut xbel = String::new();
        for i in 0..5 {
            let old = one.join(format!("old{i}"));
            write(&old, 1000 + i);
            xbel += &format!("<bookmark href=\"file://{}\"/>\n", old.display());
        }
        let new = two.join("new");
        write(&new, 10);
        xbel += &format!("<bookmark href=\"file://{}\"/>\n", new.display());
        let root = std::fs::canonicalize(&dir).unwrap();
        for provider in [
            FilesProvider::scan(&[one, two], 2),
            FilesProvider::from_recent_within(&xbel, 2, &dir, &root, &[]),
        ] {
            assert_eq!(provider.len(), 2);
            assert_eq!(provider.search("new").len(), 1);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_end_of_a_long_list_is_read() {
        let dir = tmpdir();
        let list = dir.join("list");
        std::fs::write(&list, b"old new").unwrap();
        assert_eq!(read_end(&list, 3).unwrap(), b"new");
        assert_eq!(read_end(&list, 100).unwrap(), b"old new");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A path that leads into the home from outside is on another disk, which may hang. The home
    /// itself may be a link.
    // Mutation check: go by where it leads alone, or by the canonical home alone.
    #[test]
    fn a_recent_file_outside_the_home_is_not_looked_at() {
        let dir = tmpdir();
        let root = std::fs::canonicalize(&dir).unwrap().join("real");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("notes"), b"x").unwrap();
        let (home, other) = (dir.join("home"), dir.join("other"));
        for link in [&home, &other] {
            std::os::unix::fs::symlink(&root, link).unwrap();
        }
        let found = |by: &Path| {
            let xbel = format!("<bookmark href=\"file://{}/notes\"/>", by.display());
            let found = |hung| {
                FilesProvider::from_recent_within(&xbel, 10, &home, &root, &[home.join(hung)]).len()
            };
            // The last is below one that hangs, by whichever name.
            [found("note"), found("notes")]
        };
        let found = [&home, &root, &other].map(|by| found(by));
        assert_eq!(found, [[1, 0], [1, 0], [0, 0]]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn files_from_recent_rejects_hidden_symlink_and_out_of_root_paths() {
        let root = tmpdir();
        let outside = tmpdir();
        let good = root.join("notes.txt");
        std::fs::write(&good, b"x").unwrap();
        let hidden_dir = root.join(".ssh");
        std::fs::create_dir_all(&hidden_dir).unwrap();
        let hidden = hidden_dir.join("id_rsa");
        std::fs::write(&hidden, b"key").unwrap();
        let link = root.join("link.txt");
        std::os::unix::fs::symlink(&good, &link).unwrap();
        let outsider = outside.join("away.txt");
        std::fs::write(&outsider, b"x").unwrap();
        let dir_target = root.join("adir");
        std::fs::create_dir_all(&dir_target).unwrap();

        let xbel = format!(
            "<bookmark href=\"file://{}\"/>\n\
             <bookmark href=\"file://{}\"/>\n\
             <bookmark href=\"file://{}\"/>\n\
             <bookmark href=\"file://{}\"/>\n\
             <bookmark href=\"file://{}\"/>\n",
            good.display(),
            hidden.display(),
            link.display(),
            outsider.display(),
            dir_target.display(),
        );
        let root = std::fs::canonicalize(&root).unwrap();
        let provider = FilesProvider::from_recent_within(&xbel, 10, &root, &root, &[]);
        assert_eq!(provider.len(), 1, "only the plain regular file survives");
        assert!(
            provider
                .search("notes")
                .iter()
                .any(|r| r.title == "notes.txt"),
            "the allowed file is still indexed"
        );
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    #[test]
    fn from_entries_dedupes_the_same_path_across_mtimes() {
        use std::time::Duration;

        let at = |secs: u64| Some(SystemTime::UNIX_EPOCH + Duration::from_secs(secs));
        let x = PathBuf::from("/home/u/x.txt");
        let provider = FilesProvider::from_entries(
            vec![
                FileEntry {
                    path: x.clone(),
                    name: "x.txt".to_string(),
                    modified: at(10),
                },
                FileEntry {
                    path: PathBuf::from("/home/u/mid.txt"),
                    name: "mid.txt".to_string(),
                    modified: at(20),
                },
                FileEntry {
                    path: x.clone(),
                    name: "x.txt".to_string(),
                    modified: at(30),
                },
            ],
            10,
        );
        assert_eq!(provider.len(), 2, "one entry per path, not per mtime");
        let kept = provider
            .entries
            .iter()
            .find(|entry| entry.path == x)
            .expect("x is kept");
        assert_eq!(kept.modified, at(30), "the newest mtime wins");
    }

    #[test]
    fn confined_to_home_requires_an_existing_dir_under_home() {
        let root = tmpdir();
        let inside = root.join("Documents");
        std::fs::create_dir_all(&inside).unwrap();
        let file = root.join("a.txt");
        std::fs::write(&file, b"x").unwrap();
        let outside = tmpdir();

        let home = std::fs::canonicalize(&root).unwrap();
        assert_eq!(
            confined_to_home(&inside, &home),
            Some(std::fs::canonicalize(&inside).unwrap()),
            "a real dir under home is accepted"
        );
        assert_eq!(confined_to_home(&file, &home), None, "a file is not a dir");
        assert_eq!(
            confined_to_home(&outside, &home),
            None,
            "a dir outside home is rejected"
        );
        std::fs::remove_dir_all(&home).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    /// The pages were called otherwise once, and are looked for by what is on them.
    ///
    /// Mutation check: leave the keywords out of `search`, and each of these finds nothing.
    #[test]
    fn a_settings_page_is_found_by_its_other_names() {
        for (query, page) in [
            ("behavior", "Windows"),
            ("Keybindings", "Shortcuts"),
            ("wallpaper", "Appearance"),
            ("dark", "Appearance"),
            ("light", "Appearance"),
            ("mode", "Appearance"),
            ("gtk", "Themes"),
            ("cursor", "Themes"),
            ("pointer", "Themes"),
            ("font", "Themes"),
            ("icon", "Themes"),
            ("monitor", "Displays"),
        ] {
            let found = SettingsProvider.search(query);
            let titles: Vec<&str> = found.iter().map(|it| it.title.as_str()).collect();
            assert_eq!(titles, [page], "{query}");
        }
    }

    #[test]
    fn the_app_id_stays_in_sync_with_the_desktop_file() {
        let desktop = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../settings/data/org.icedtea.Settings.desktop");
        assert_eq!(
            SETTINGS_APP_ID,
            desktop
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default(),
            "SETTINGS_APP_ID drifted from the settings desktop file stem"
        );
    }

    /// Settings and Files are installed by the VM's provisioning as the other programs are,
    /// with the desktop file and the icon that the Start menu shows it by.
    ///
    /// Mutation check: leave it out of `provision-build.sh`, or rename the icon.
    #[test]
    fn provisioning_installs_our_programs_whole() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let read = |path: &str| std::fs::read_to_string(root.join(path)).expect(path);
        let script = read("vagrant/provision-build.sh");
        let links = script.lines().find(|line| line.starts_with("for bin in "));
        let links = links.expect("the links");
        // The notices of the session say to run it.
        assert!(links.contains(" registry;"), "{links}");
        for (of, id) in [
            ("settings", SETTINGS_APP_ID),
            ("files", icedtea_contract::FILES_APP_ID),
        ] {
            let entry = format!("{of}/data/{id}.desktop");
            let desktop = read(&entry);
            let value = |key: &str| {
                let line = desktop.lines().find_map(|line| line.strip_prefix(key));
                line.expect(key).to_string()
            };
            let icons = format!("{of}/data/icons/hicolor");
            let icon = format!("{icons}/scalable/apps/{}.svg", value("Icon="));
            assert!(root.join(&icon).is_file(), "{icon}");
            let command = value("Exec=");
            let program = command.split(' ').next().expect("a program");
            assert!(links.contains(&format!(" {program} ")), "{program}");
            let installed = format!("/usr/local/share/applications/{id}.desktop");
            for path in [icons, entry, installed] {
                assert!(script.contains(&path), "{path}");
            }
        }
    }

    #[test]
    fn files_search_matches_name_and_path_and_ranks_newer_first() {
        use std::time::Duration;

        let provider = FilesProvider::from_entries(
            vec![
                FileEntry {
                    path: PathBuf::from("/home/u/old-report.txt"),
                    name: "old-report.txt".to_string(),
                    modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(10)),
                },
                FileEntry {
                    path: PathBuf::from("/home/u/report.txt"),
                    name: "report.txt".to_string(),
                    modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(20)),
                },
            ],
            10,
        );
        let hits = provider.search("report");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].title, "report.txt", "newest first by weight");
        assert!(hits[0].weight > hits[1].weight);
        assert_eq!(hits[0].kind, ProviderKind::File);
        assert!(hits[0].id.ends_with("report.txt"));
        // A path-component query matches even when the file name does not.
        let by_dir = provider.search("home");
        assert_eq!(by_dir.len(), 2, "the directory component is searchable");
        let score = |hits: &[SearchResult]| hits.iter().map(|hit| hit.score).max();
        assert_eq!((score(&hits), score(&by_dir)), (Some(240), Some(25)));
    }

    /// The entries of the programs themselves, as of 2026: what they say differs from what one
    /// would think. (foot has no word on terminals but in its `GenericName`, both of Thunar's
    /// first two run `thunar`, and GIMP runs `gimp-3.0`.)
    const ENTRIES: [(&str, &str); 7] = [
        (
            "firefox",
            "Name=Firefox\nGenericName=Web Browser\nExec=firefox %u\n\
             Keywords=Internet;WWW;Web;Explorer;",
        ),
        (
            "foot",
            "Name=Foot\nGenericName=Terminal\nExec=foot\n\
             Keywords=shell;prompt;command;commandline;",
        ),
        (
            "gimp",
            "Name=GNU Image Manipulation Program\nGenericName=Image Editor\nExec=gimp-3.0 %U\n\
             Keywords=GIMP;graphic;design;illustration;painting;",
        ),
        (
            "thunar",
            "Name=Thunar File Manager\nGenericName=File Manager\nExec=thunar %U\n\
             Keywords=file manager;explorer;finder;browser;folders;directory;directories;\
             partitions;drives;network;devices;rename;move;copy;delete;permissions;home;trash;",
        ),
        (
            "thunar-bulk-rename",
            "Name=Bulk Rename\nGenericName=Bulk Rename\nExec=thunar --bulk-rename %F\n\
             Keywords=bulk;renamer;renaming;thunar;files;folders;directory;directories;",
        ),
        (
            "thunar-settings",
            "Name=Thunar Preferences\nExec=thunar-settings\n\
             Keywords=thunar;settings;preferences;configure;thumbnails;file size;date format;\
             shortcuts pane;tree view;tabs;",
        ),
        (
            "thunar-volman-settings",
            "Name=Removable Drives and Media\nExec=thunar-volman-settings",
        ),
    ];

    /// All of a name or of an app's command, the start of a name, the start of a word in it,
    /// all of a keyword, some of one, the middle of a word. Apps come before files, and those with
    /// the keyword, or it as a word in one, before a file whose name is not all of it.
    // Mutation checks: swap any two of the scores that follow each other; do not put files
    // last; leave out the generic name; count a command with an argument, or not one with a
    // version.
    #[test]
    fn a_search_finds_what_is_meant() {
        use super::super::parse_entry_with_id;

        let settings = include_str!("../../../settings/data/org.icedtea.Settings.desktop");
        let app = |(id, text): &(&str, &str)| {
            parse_entry_with_id(id, &format!("[Desktop Entry]\n{text}\n")).expect("an app")
        };
        let mut entries: Vec<_> = ENTRIES.iter().map(app).collect();
        entries.push(parse_entry_with_id(SETTINGS_APP_ID, settings).expect("an app"));
        let index = DesktopIndex::from_entries(entries);
        let names = [
            "my-gimp-notes.txt",
            "gimpel.txt",
            "thunar-list.txt",
            "file-list.txt",
            "browser-notes.txt",
            "web browser.txt",
            "browser",
            "Terminal",
            "terminal.txt",
            "folders.txt",
            "determined.txt",
            "profile.txt",
            "my-settings.ini",
            "appearance.txt",
            "shellac.txt",
        ];
        let file = |name: &&str| FileEntry {
            path: PathBuf::from("/home/u/Documents").join(name),
            name: (*name).to_string(),
            modified: None,
        };
        let files = FilesProvider::from_entries(names.iter().map(file).collect(), 20);
        let recency = RecencyStore::default();
        let apps = AppsProvider {
            index: &index,
            recency: &recency,
        };
        let find = |query: &str| -> Vec<String> {
            let all = [
                files.search(query),
                SettingsProvider.search(query),
                apps.search(query),
            ];
            let ranked = rank_results(all.concat()).into_iter();
            ranked.take(5).map(|result| result.title).collect()
        };
        let table: [(&str, &[&str]); 13] = [
            ("monitor", &["Displays", "icedtea Settings"]),
            (
                "browser",
                &[
                    "browser",
                    "Thunar File Manager",
                    "Firefox",
                    "browser-notes.txt",
                    "web browser.txt",
                ],
            ),
            ("web", &["Firefox", "web browser.txt"]),
            (
                "file",
                &[
                    "Thunar File Manager",
                    "Thunar Preferences",
                    "file-list.txt",
                    "Bulk Rename",
                    "profile.txt",
                ],
            ),
            (
                "settings",
                &[
                    "icedtea Settings",
                    "Thunar Preferences",
                    "my-settings.ini",
                    "Removable Drives and Media",
                    "Appearance",
                ],
            ),
            (
                "gimp",
                &[
                    "GNU Image Manipulation Program",
                    "gimpel.txt",
                    "my-gimp-notes.txt",
                ],
            ),
            (
                "term",
                &[
                    "Terminal",
                    "terminal.txt",
                    "Foot",
                    "Windows",
                    "determined.txt",
                ],
            ),
            ("terminal", &["Terminal", "Foot", "Windows", "terminal.txt"]),
            (
                "thunar",
                &[
                    "Thunar File Manager",
                    "Thunar Preferences",
                    "Bulk Rename",
                    "thunar-list.txt",
                    "Removable Drives and Media",
                ],
            ),
            (
                "folders",
                &["Bulk Rename", "Thunar File Manager", "folders.txt"],
            ),
            ("foot", &["Foot"]),
            (
                "appearance",
                &["Appearance", "icedtea Settings", "appearance.txt"],
            ),
            ("hell", &["shellac.txt", "Foot"]),
        ];
        for (query, expected) in table {
            assert_eq!(find(query), expected, "{query}");
        }
    }

    /// Its use does not bring the settings app before the page that was asked for, and no other app
    /// loses its place to that.
    // Mutation checks: leave the settings app where its weight has it; have it after each page.
    #[test]
    fn a_settings_page_comes_before_the_settings_app() {
        let result = |kind, id: &str, score, weight| SearchResult {
            kind,
            id: id.to_string(),
            title: id.to_string(),
            subtitle: None,
            score,
            weight,
        };
        let order = |results| -> Vec<String> {
            let ranked = rank_results(results).into_iter();
            ranked.map(|result| result.id).collect()
        };
        let all = |app, page| {
            vec![
                result(ProviderKind::App, SETTINGS_APP_ID, app, 9),
                result(ProviderKind::App, "most-used", app, 20),
                result(ProviderKind::App, "unused", app, 0),
                result(ProviderKind::Settings, "displays", page, 0),
            ]
        };
        let (own, page) = (SETTINGS_APP_ID, "displays");
        assert_eq!(order(all(250, 250)), ["most-used", page, own, "unused"]);
        assert_eq!(order(all(300, 25)), ["most-used", own, "unused", page]);
    }

    #[test]
    fn files_search_empty_query_returns_nothing() {
        let provider = FilesProvider {
            entries: vec![FileEntry {
                path: PathBuf::from("/tmp/a"),
                name: "a".to_string(),
                modified: None,
            }],
        };
        assert!(provider.search("   ").is_empty());
    }

    #[test]
    fn settings_search_matches_titles_names_and_the_generic_word() {
        let settings = SettingsProvider;
        assert_eq!(settings.search("display")[0].id, "displays", "title match");
        assert_eq!(
            settings.search("keybind")[0].id,
            "keybindings",
            "partial title match"
        );
        assert_eq!(
            settings.search("settings").len(),
            SETTINGS_PAGES.len(),
            "the generic word reaches every page"
        );
        assert!(settings.search("zzzz").is_empty());
        assert_eq!(
            settings.search("appearance")[0].kind,
            ProviderKind::Settings
        );
    }

    #[test]
    fn apps_search_scores_and_weights_from_the_index() {
        use super::super::{DesktopEntry, Matcher};

        let index = DesktopIndex::from_entries(vec![
            DesktopEntry {
                id: "firefox".to_string(),
                name: "Firefox".to_string(),
                generic_name: None,
                exec: "firefox".to_string(),
                icon: None,
                categories: Vec::new(),
                keywords: Vec::new(),
                nodisplay: false,
                hidden: false,
                only_show_in: Vec::new(),
                not_show_in: Vec::new(),
                wm_class: None,
                terminal: false,
                try_exec: None,
                application: true,
                mime_types: Vec::new(),
                autostart: None,
                image: None,
            },
            DesktopEntry {
                id: "firetrap".to_string(),
                name: "Fire Trap".to_string(),
                generic_name: None,
                exec: "firetrap".to_string(),
                icon: None,
                categories: Vec::new(),
                keywords: Vec::new(),
                nodisplay: false,
                hidden: false,
                only_show_in: Vec::new(),
                not_show_in: Vec::new(),
                wm_class: None,
                terminal: false,
                try_exec: None,
                application: true,
                mime_types: Vec::new(),
                autostart: None,
                image: None,
            },
        ]);
        let mut recency = RecencyStore::default();
        recency.record("firetrap");
        let provider = AppsProvider {
            index: &index,
            recency: &recency,
        };
        let results = rank_results(provider.search("fire"));
        assert_eq!(results.len(), 2);
        // Both prefix-match; the adaptive weight lifts the launched one.
        assert_eq!(results[0].id, "firetrap");
        // And the provider agrees with the matcher over the same data.
        let matcher_top = Matcher::new(&index).with_recency(&recency).rank("fire");
        assert_eq!(matcher_top[0].id, results[0].id);
    }

    #[test]
    fn rank_results_pins_the_cross_provider_order() {
        let results = vec![
            SearchResult {
                kind: ProviderKind::File,
                id: "file".to_string(),
                title: "Zebra".to_string(),
                subtitle: None,
                score: 200,
                weight: 9,
            },
            SearchResult {
                kind: ProviderKind::App,
                id: "app".to_string(),
                title: "Zebra".to_string(),
                subtitle: None,
                score: 200,
                weight: 1,
            },
            SearchResult {
                kind: ProviderKind::Settings,
                id: "settings".to_string(),
                title: "Zebra".to_string(),
                subtitle: None,
                score: 200,
                weight: 1,
            },
            SearchResult {
                kind: ProviderKind::File,
                id: "stronger".to_string(),
                title: "Zebra".to_string(),
                subtitle: None,
                score: 300,
                weight: 0,
            },
        ];
        let ranked = rank_results(results);
        let ids: Vec<&str> = ranked.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["stronger", "app", "settings", "file"],
            "score, then files last, then kind rank (App, Settings, File), then title/id"
        );
    }
}
