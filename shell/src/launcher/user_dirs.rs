//! The user's own folders (Documents, Music and so on), as `user-dirs.dirs` of xdg-user-dirs has
//! them. This is the one reader of that file here: for the menu's rail and for the file search.
//!
//! All of it is read on threads of its own. Any of the folders may be on a disk that hangs, and
//! the menu waits for none.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use icedtea_ui::view::InboxSender;

use super::provider::{
    FilesProvider, ProviderKind, SearchProvider, SearchResult, home_dir, read_bounded,
};
use super::{default_recent_path, file_score};
use crate::launcher_view::LauncherMsg;

/// The most that is read of `user-dirs.dirs`, which has a line for each folder.
const MAX_BYTES: u64 = 64 * 1024;

/// How long the folders have to say that they are there.
const ANSWER: Duration = Duration::from_secs(1);

/// How long a folder that was clicked has to say that it is not. This one is waited for.
const CLICK_ANSWER: Duration = Duration::from_millis(150);

/// A folder that the menu has a use for. The others of the file are left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UserDir {
    Desktop,
    Documents,
    Download,
    Music,
    Pictures,
    Videos,
}

impl UserDir {
    pub const ALL: [Self; 6] = [
        Self::Desktop,
        Self::Documents,
        Self::Download,
        Self::Music,
        Self::Pictures,
        Self::Videos,
    ];

    /// Its `XDG_…_DIR`.
    fn key(self) -> &'static [u8] {
        match self {
            Self::Desktop => b"DESKTOP",
            Self::Documents => b"DOCUMENTS",
            Self::Download => b"DOWNLOAD",
            Self::Music => b"MUSIC",
            Self::Pictures => b"PICTURES",
            Self::Videos => b"VIDEOS",
        }
    }

    /// Its name where there is no `user-dirs.dirs`.
    fn usual_name(self) -> &'static str {
        match self {
            Self::Desktop => "Desktop",
            Self::Documents => "Documents",
            Self::Download => "Downloads",
            Self::Music => "Music",
            Self::Pictures => "Pictures",
            Self::Videos => "Videos",
        }
    }

    /// What it is called in the ids of the menu.
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Documents => "documents",
            Self::Download => "downloads",
            Self::Music => "music",
            Self::Pictures => "pictures",
            Self::Videos => "videos",
        }
    }

    /// A theme that does not have it has `folder-symbolic`, which is drawn then.
    #[must_use]
    pub fn icon(self) -> &'static str {
        match self {
            Self::Desktop => "user-desktop-symbolic",
            Self::Documents => "folder-documents-symbolic",
            Self::Download => "folder-download-symbolic",
            Self::Music => "folder-music-symbolic",
            Self::Pictures => "folder-pictures-symbolic",
            Self::Videos => "folder-videos-symbolic",
        }
    }
}

/// Where each folder is that is not switched off, whether it exists or not.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserDirs(Vec<(UserDir, PathBuf)>);

impl UserDirs {
    /// Those of the `user-dirs.dirs` in `config`. Without one, those with the usual names.
    #[must_use]
    pub fn read(config: &Path, home: &Path) -> Self {
        match read_bounded(&config.join("user-dirs.dirs"), MAX_BYTES) {
            Ok(text) => Self::parse(&text, home),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Self(
                UserDir::ALL
                    .map(|dir| (dir, home.join(dir.usual_name())))
                    .into(),
            ),
            Err(err) => {
                tracing::warn!(%err, "cannot read user-dirs.dirs; the menu has no folders");
                Self::default()
            }
        }
    }

    /// The file is for a shell, but only this form of a line is allowed: `XDG_…_DIR="$HOME/…"`,
    /// or an absolute path in the quotes, with `\` before what a shell would take for its own. Any
    /// other line is passed over, and the last one of a folder counts, as with `xdg-user-dir`.
    #[must_use]
    pub fn parse(text: &[u8], home: &Path) -> Self {
        let mut found = Vec::<(UserDir, PathBuf)>::new();
        for line in text.split(|byte| *byte == b'\n') {
            if let Some((dir, path)) = parse_line(line, home) {
                found.retain(|(other, _)| *other != dir);
                found.push((dir, path));
            }
        }
        // Switched off.
        found.retain(|(_, path)| !path.components().eq(home.components()));
        found.sort_by_key(|(dir, _)| UserDir::ALL.iter().position(|other| other == dir));
        Self(found)
    }

    #[must_use]
    pub fn get(&self, dir: UserDir) -> Option<&Path> {
        let found = self.0.iter().find(|(other, _)| *other == dir);
        found.map(|(_, path)| path.as_path())
    }
}

fn parse_line(line: &[u8], home: &Path) -> Option<(UserDir, PathBuf)> {
    let line = line.trim_ascii_start().strip_prefix(b"XDG_")?;
    let key_end = line.iter().position(|byte| *byte == b'=')?;
    let key = line[..key_end].strip_suffix(b"_DIR")?;
    let dir = UserDir::ALL.into_iter().find(|dir| dir.key() == key)?;
    let quoted = line[key_end + 1..].trim_ascii_start().strip_prefix(b"\"")?;
    let (is_in_home, rest) = match quoted.strip_prefix(b"$HOME") {
        // Not of "$HOMEWORK".
        Some(rest) if matches!(rest.first(), None | Some(b'/' | b'"')) => (true, rest),
        Some(_) => return None,
        None if quoted.starts_with(b"/") => (false, quoted),
        None => return None,
    };
    let mut path = Vec::with_capacity(rest.len());
    let mut bytes = rest.iter().copied();
    while let Some(byte) = bytes.next() {
        match byte {
            b'"' => break,
            b'\\' => path.push(bytes.next().unwrap_or(b'\\')),
            // No path has it.
            0 => return None,
            _ => path.push(byte),
        }
    }
    let path = Path::new(OsStr::from_bytes(&path));
    let path = match is_in_home {
        true => home.join(path.strip_prefix("/").unwrap_or(path)),
        false => path.to_path_buf(),
    };
    Some((dir, path))
}

/// One of the folders in the rail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    pub dir: UserDir,
    /// As the user sees it: the folder's own, in whichever language.
    pub name: String,
    pub path: String,
}

/// Those of `dirs` that the rail has, top to bottom. There are no icons on the desktop, so that
/// folder is of no use here.
fn in_rail(dirs: &UserDirs) -> Vec<Folder> {
    let mut folders = Vec::<Folder>::new();
    for (dir, path) in &dirs.0 {
        // What the opener takes is text.
        let name = path.file_name().and_then(OsStr::to_str);
        let (Some(name), Some(path)) = (name, path.to_str()) else {
            continue;
        };
        let is_there = folders.iter().any(|folder| folder.path == path);
        if *dir != UserDir::Desktop && !is_there {
            folders.push(Folder {
                dir: *dir,
                name: name.to_string(),
                path: path.to_string(),
            });
        }
    }
    folders
}

/// The folders as search results, before all files that match as well.
pub struct FoldersProvider<'a>(pub &'a [Folder]);

impl SearchProvider for FoldersProvider<'_> {
    fn kind(&self) -> ProviderKind {
        ProviderKind::File
    }

    fn search(&self, query: &str) -> Vec<SearchResult> {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return Vec::new();
        }
        let found = self.0.iter().filter_map(|folder| {
            let score = file_score(&folder.name.to_lowercase(), &query);
            let parent = Path::new(&folder.path).parent();
            (score > 0).then(|| SearchResult {
                kind: ProviderKind::File,
                id: folder.path.clone(),
                title: folder.name.clone(),
                subtitle: parent.map(|parent| parent.display().to_string()),
                score,
                weight: u64::MAX,
            })
        });
        found.collect()
    }
}

/// Why the folder at `path` cannot be opened, if that is known soon.
#[must_use]
pub fn why_gone(path: &str) -> Option<std::io::Error> {
    let (tell, told) = std::sync::mpsc::channel();
    let path = PathBuf::from(path);
    let look = move || {
        let _ = tell.send(std::fs::metadata(path).err());
    };
    let thread = std::thread::Builder::new().name("launcher-folder".into());
    thread.spawn(look).ok()?;
    told.recv_timeout(CLICK_ANSWER).ok().flatten()
}

/// Where all of it is.
#[derive(Debug, Clone)]
pub struct Places {
    pub home: PathBuf,
    /// `$XDG_CONFIG_HOME`.
    pub config: PathBuf,
    /// The list of the files used last.
    pub recent: PathBuf,
}

impl Places {
    /// `None` without a home.
    #[must_use]
    pub fn from_env() -> Option<Self> {
        let home = home_dir()?;
        let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
        let config = config.filter(|path| path.is_absolute());
        Some(Self {
            config: config.unwrap_or_else(|| home.join(".config")),
            recent: default_recent_path(),
            home,
        })
    }
}

/// What reads the folders for all menus of the shell, one after the other, and tells the one that
/// is open. Each look is a new one, and none is taken while no menu opens.
#[derive(Clone)]
pub struct FolderReader {
    places: Option<Places>,
    state: Arc<Mutex<State>>,
    /// Whether a folder exists. The tests have one that hangs.
    is_there: fn(&Path) -> bool,
}

#[derive(Default)]
struct State {
    /// What there was the last time.
    folders: Vec<Folder>,
    /// Each stays so if a disk hangs, and there is no second thread to hang with it.
    is_reading: bool,
    is_indexing: bool,
    /// The folders that have yet to say whether they are there.
    asked: Vec<PathBuf>,
    /// The menu that was opened last.
    menu: Option<InboxSender<LauncherMsg>>,
}

impl State {
    /// The menu may be gone by now.
    fn tell_menu(&self, news: LauncherMsg) {
        if let Some(menu) = &self.menu {
            let _ = menu.send(news);
        }
    }
}

impl FolderReader {
    #[must_use]
    pub fn new(places: Option<Places>) -> Self {
        Self {
            places,
            state: Arc::default(),
            is_there: Path::is_dir,
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// For a menu that opens: the folders as they were the last time. How they are now comes to
    /// `menu`, and then the files to search.
    pub fn open(&self, menu: InboxSender<LauncherMsg>) -> Vec<Folder> {
        let mut state = self.state();
        state.menu = Some(menu);
        if let Some(places) = self.places.clone()
            && !state.is_reading
        {
            let reader = self.clone();
            let thread = std::thread::Builder::new().name("launcher-folders".into());
            let read = thread.spawn(move || reader.read(&places));
            state.is_reading = read
                .inspect_err(|err| tracing::warn!(%err, "the menu's folders are not read"))
                .is_ok();
        }
        state.folders.clone()
    }

    fn read(&self, places: &Places) {
        let mut dirs = UserDirs::read(&places.config, &places.home);
        self.keep_existing(&mut dirs);
        let folders = in_rail(&dirs);
        {
            let mut state = self.state();
            state.is_reading = false;
            if state.folders != folders {
                state.folders.clone_from(&folders);
                state.tell_menu(LauncherMsg::FoldersRead(folders));
            }
            if std::mem::replace(&mut state.is_indexing, true) {
                return;
            }
        }
        let searched = [UserDir::Desktop, UserDir::Documents, UserDir::Download];
        let searched: Vec<&Path> = searched.iter().filter_map(|dir| dirs.get(*dir)).collect();
        let files = FilesProvider::index(&searched, &places.recent, &places.home);
        let mut state = self.state();
        state.is_indexing = false;
        state.tell_menu(LauncherMsg::FilesRead(Arc::new(files)));
    }

    /// Leave out what is no folder, or does not say so in time. Nobody asks a second time while
    /// the first question has no answer.
    fn keep_existing(&self, dirs: &mut UserDirs) {
        let (tell, told) = std::sync::mpsc::channel();
        for (_, path) in &dirs.0 {
            let mut state = self.state();
            if state.asked.contains(path) {
                continue;
            }
            let (tell, reader, path) = (tell.clone(), self.clone(), path.clone());
            let asked = path.clone();
            let ask = move || {
                let is_there = (reader.is_there)(&path);
                reader.state().asked.retain(|asked| *asked != path);
                if is_there {
                    let _ = tell.send(path);
                }
            };
            let thread = std::thread::Builder::new().name("launcher-folder".into());
            if thread.spawn(ask).is_ok() {
                state.asked.push(asked);
            }
        }
        drop(tell);
        let until = Instant::now() + ANSWER;
        let mut there = Vec::new();
        loop {
            match told.recv_timeout(until.saturating_duration_since(Instant::now())) {
                Ok(path) => there.push(path),
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    tracing::warn!(
                        "a folder of the user does not answer; the menu goes without it"
                    );
                    break;
                }
            }
        }
        dirs.0.retain(|(_, path)| there.contains(path));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use icedtea_ui::view::Inbox;

    fn all(text: &str) -> Vec<(UserDir, String)> {
        let dirs = UserDirs::parse(text.as_bytes(), Path::new("/home/me"));
        let dirs = dirs.0.into_iter();
        dirs.map(|(dir, path)| (dir, path.display().to_string()))
            .collect()
    }

    /// What `xdg-user-dirs-update` writes, a shell would read and `xdg-user-dir` finds.
    // Mutation check: drop the unescaping, the "$HOMEWORK" rule, the one for a folder that is
    // switched off, or take the first of two lines.
    #[test]
    fn the_file_is_read_as_its_own_tool_reads_it() {
        use UserDir::*;
        let one = |line: &str| all(line).pop().map(|(_, path)| path);
        for (line, path) in [
            (r#"XDG_MUSIC_DIR="$HOME/Musik""#, Some("/home/me/Musik")),
            (r#"  XDG_MUSIC_DIR="$HOME/a b/ü""#, Some("/home/me/a b/ü")),
            (r#"XDG_MUSIC_DIR="/mnt/music""#, Some("/mnt/music")),
            (
                r#"XDG_MUSIC_DIR="$HOME/\$5 \"x\" \\""#,
                Some(r#"/home/me/$5 "x" \"#),
            ),
            (r#"XDG_MUSIC_DIR="$HOME/a" # mine"#, Some("/home/me/a")),
            (
                r#"XDG_MUSIC_DIR="$HOME/unclosed"#,
                Some("/home/me/unclosed"),
            ),
            ("XDG_MUSIC_DIR=\"$HOME/dos\"\r", Some("/home/me/dos")),
            // Switched off.
            (r#"XDG_MUSIC_DIR="$HOME/""#, None),
            (r#"XDG_MUSIC_DIR="$HOME""#, None),
            (r#"XDG_MUSIC_DIR="$HOME/.""#, None),
            (r#"XDG_MUSIC_DIR="/home/me/""#, None),
            // Not in this form.
            (r#"#XDG_MUSIC_DIR="$HOME/a""#, None),
            (r#"XDG_MUSIC_DIR="$HOMEWORK/a""#, None),
            (r#"XDG_MUSIC_DIR="Music""#, None),
            (r#"XDG_MUSIC_DIR="~/Music""#, None),
            (r#"XDG_MUSIC_DIR="$(reboot)""#, None),
            (r#"XDG_MUSIC_DIR=$HOME/a"#, None),
            (r#"XDG_MUSIC_DIR ="$HOME/a""#, None),
            (r#"XDG_MUSIC="$HOME/a""#, None),
            (r#"XDG_MUSICAL_DIR="$HOME/a""#, None),
            ("XDG_MUSIC_DIR=\"$HOME/a\0b\"", None),
            (r#"XDG_MUSIC_DIR=""#, None),
            (r#"XDG_MUSIC_DIR=""""#, None),
            ("XDG_", None),
            ("=", None),
        ] {
            assert_eq!(one(line).as_deref(), path, "{line}");
        }
        assert_eq!(
            all(
                "XDG_VIDEOS_DIR=\"/v\"\nXDG_MUSIC_DIR=\"/a\"\nnonsense\nXDG_MUSIC_DIR=\"/b\"\n\
                 XDG_MUSIC_DIR=\"c\"\nXDG_PROJECTS_DIR=\"/p\""
            ),
            [(Music, "/b".to_string()), (Videos, "/v".to_string())]
        );
        let off = "XDG_MUSIC_DIR=\"/a\"\nXDG_MUSIC_DIR=\"$HOME/\"";
        assert!(all(off).is_empty(), "the last line counts");
    }

    /// The rail shows and opens text, each folder once.
    #[test]
    fn the_rail_has_no_folder_without_a_name_and_none_twice() {
        let text = b"XDG_DESKTOP_DIR=\"/d\"\nXDG_DOCUMENTS_DIR=\"/\"\nXDG_DOWNLOAD_DIR=\"/a/..\"\n\
            XDG_MUSIC_DIR=\"/media\"\nXDG_PICTURES_DIR=\"/\xff\"\nXDG_VIDEOS_DIR=\"/media\"";
        let folders = in_rail(&UserDirs::parse(text, Path::new("/home/me")));
        assert_eq!(
            folders,
            [Folder {
                dir: UserDir::Music,
                name: "media".to_string(),
                path: "/media".to_string()
            }]
        );
    }

    struct Home {
        dir: tempfile::TempDir,
        reader: FolderReader,
    }

    impl Home {
        fn new(folders: &[&str]) -> Self {
            let dir = tempfile::tempdir().expect("a home");
            let places = Places {
                home: dir.path().join("home"),
                config: dir.path().join("config"),
                recent: dir.path().join("recent"),
            };
            std::fs::create_dir_all(&places.config).expect("a config");
            for folder in folders {
                std::fs::create_dir_all(places.home.join(folder)).expect("a folder");
            }
            Self {
                dir,
                reader: FolderReader::new(Some(places)),
            }
        }

        fn path(&self, path: &str) -> PathBuf {
            self.dir.path().join(path)
        }

        /// A menu that opens: what it has at first, and what it is told until it has the files.
        fn open(&self) -> (Vec<Folder>, Option<Vec<Folder>>, Arc<FilesProvider>) {
            let (inbox, menu) = Inbox::new().expect("an inbox");
            let first = self.reader.open(menu);
            let mut folders = None;
            let start = Instant::now();
            loop {
                assert!(start.elapsed() < Duration::from_secs(20), "nothing comes");
                match inbox.try_recv() {
                    Some(LauncherMsg::FoldersRead(read)) => folders = Some(read),
                    Some(LauncherMsg::FilesRead(files)) => return (first, folders, files),
                    Some(other) => panic!("{other:?}"),
                    None => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        }
    }

    fn names(folders: &[Folder]) -> Vec<&str> {
        folders.iter().map(|folder| &*folder.name).collect()
    }

    /// Each menu has at once what the last one had, and hears only of what is new.
    // Mutation check: send the folders always, or do not keep them; look at the files of
    // folders that are switched off.
    #[test]
    fn a_menu_has_the_folders_that_there_are() {
        let home = Home::new(&["Dokumente", "Music", "Videos", "Documents"]);
        std::fs::write(home.path("home/Dokumente/letter.txt"), b"x").expect("a file");
        std::fs::write(home.path("home/Documents/other.txt"), b"x").expect("a file");
        std::fs::write(home.path("home/a file"), b"x").expect("a file");
        let config = "XDG_DOCUMENTS_DIR=\"$HOME/Dokumente\"\nXDG_MUSIC_DIR=\"$HOME/Music\"\n\
            XDG_DOWNLOAD_DIR=\"$HOME/\"\nXDG_PICTURES_DIR=\"$HOME/gone\"\n\
            XDG_VIDEOS_DIR=\"$HOME/a file\"\n";
        std::fs::write(home.path("config/user-dirs.dirs"), config).expect("the config");

        let (first, then, files) = home.open();
        assert!(first.is_empty());
        assert_eq!(names(&then.expect("news")), ["Dokumente", "Music"]);
        assert_eq!(files.search("txt").len(), 1, "one is a folder of the user");

        let (first, then, _) = home.open();
        assert_eq!((names(&first), then), (vec!["Dokumente", "Music"], None));

        std::fs::remove_dir(home.path("home/Music")).expect("removed");
        let (_, then, _) = home.open();
        assert_eq!(names(&then.expect("news")), ["Dokumente"]);
    }

    /// Where nothing has written the file: see `icedtea-user-dirs`.
    #[test]
    fn without_a_file_the_usual_names_count() {
        let home = Home::new(&["Documents", "Downloads", "Desktop", "Public", "Work"]);
        let (_, then, _) = home.open();
        assert_eq!(names(&then.expect("news")), ["Documents", "Downloads"]);
        // One that cannot be read says nothing of what is on or off. A pipe would hang.
        std::fs::create_dir(home.path("config/user-dirs.dirs")).expect("no file");
        let (_, then, _) = home.open();
        assert_eq!(then, Some(Vec::new()));
    }

    /// The others are there soon, and however often the menu opens, one thread waits.
    // Mutation check: wait for all answers, or ask again.
    #[test]
    fn a_folder_on_a_disk_that_hangs_holds_up_nothing() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static ASKED: AtomicUsize = AtomicUsize::new(0);
        let mut home = Home::new(&["Documents", "Music"]);
        home.reader.is_there = |path| {
            if path.ends_with("Music") {
                ASKED.fetch_add(1, Ordering::SeqCst);
                loop {
                    std::thread::park();
                }
            }
            path.is_dir()
        };
        let start = Instant::now();
        let (inbox, menu) = Inbox::<LauncherMsg>::new().expect("an inbox");
        assert!(home.reader.open(menu).is_empty());
        assert!(start.elapsed() < Duration::from_millis(500), "it waited");
        drop(inbox);
        for _ in 0..3 {
            let (first, then, _) = home.open();
            let folders = then.unwrap_or(first);
            assert_eq!(names(&folders), ["Documents"]);
        }
        assert_eq!(ASKED.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_folder_that_is_gone_is_known_by_its_error() {
        let home = Home::new(&["Music"]);
        let why = |path: &str| why_gone(&home.path(path).display().to_string());
        assert!(why("home/Music").is_none());
        let gone = why("home/Videos").expect("it is not there");
        assert_eq!(gone.kind(), std::io::ErrorKind::NotFound);
    }
}
