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
use std::time::Duration;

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
pub const CLICK_ANSWER: Duration = Duration::from_millis(150);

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
        let is_there = folders
            .iter()
            .any(|folder| Path::new(&folder.path) == Path::new(path));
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

/// Why the folder at `path` cannot be opened, if that is known within `limit`.
#[must_use]
pub fn why_gone(path: &str, limit: Duration) -> Option<std::io::Error> {
    let (tell, told) = std::sync::mpsc::channel();
    let path = PathBuf::from(path);
    let look = move || {
        let _ = tell.send(std::fs::metadata(path).err());
    };
    let thread = std::thread::Builder::new().name("launcher-folder".into());
    thread.spawn(look).ok()?;
    told.recv_timeout(limit).ok().flatten()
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
    /// [`FilesProvider::index`].
    find_files: fn(&[PathBuf], &Path) -> FilesProvider,
    /// [`FilesProvider::recent`], which may hang as well.
    find_recent: fn(&Path, &Path, &[PathBuf]) -> FilesProvider,
    /// How long the menu that is open keeps the folders of the last time for those that do not
    /// answer.
    answer: Duration,
}

/// Work that one thread does at a time, and once more if it is asked for meanwhile.
#[derive(Default)]
struct Work {
    is_on: bool,
    is_asked_for: bool,
}

impl Work {
    /// Whether it is for the caller to do.
    fn start(&mut self) -> bool {
        self.is_asked_for = self.is_on;
        !std::mem::replace(&mut self.is_on, true)
    }

    /// Whether to do it again.
    fn goes_on(&mut self) -> bool {
        self.is_on = std::mem::take(&mut self.is_asked_for);
        self.is_on
    }
}

#[derive(Default)]
struct State {
    /// What there was the last time.
    folders: Vec<Folder>,
    files: Option<Arc<FilesProvider>>,
    /// The two parts of `files`: those in the folders, and those of the recent list.
    found: FilesProvider,
    recent: FilesProvider,
    /// Where the folders are to be, by the last look at the user's file.
    dirs: UserDirs,
    /// Those that said since that they are there.
    there: Vec<PathBuf>,
    /// The same for the look that is being taken, until it ends.
    answers: Vec<PathBuf>,
    /// Those that have yet to say it. If a disk hangs they stay, and no second thread hangs with
    /// it. So it is with the next three.
    asked: Vec<PathBuf>,
    is_reading: bool,
    indexing: Work,
    reading_recent: Work,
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

    fn existing(&self) -> UserDirs {
        let mut dirs = self.dirs.clone();
        dirs.0.retain(|(_, path)| self.there.contains(path));
        dirs
    }

    /// Have the rail as the folders are by now.
    fn refresh(&mut self) {
        let folders = in_rail(&self.existing());
        if self.folders != folders {
            self.folders.clone_from(&folders);
            self.tell_menu(LauncherMsg::FoldersRead(folders));
        }
    }

    /// Have the search as the files are by now.
    fn refresh_files(&mut self) {
        let mut files = self.found.clone();
        files.merge(self.recent.clone());
        let files = Arc::new(files);
        self.files = Some(Arc::clone(&files));
        self.tell_menu(LauncherMsg::FilesRead(files));
    }

    /// The folders whose files are searched.
    fn searched(&self) -> Vec<PathBuf> {
        let dirs = self.existing();
        let searched = [UserDir::Desktop, UserDir::Documents, UserDir::Download];
        let searched = searched.iter().filter_map(|dir| dirs.get(*dir));
        searched.map(Path::to_path_buf).collect()
    }
}

impl FolderReader {
    #[must_use]
    pub fn new(places: Option<Places>) -> Self {
        Self {
            places,
            state: Arc::default(),
            is_there: Path::is_dir,
            find_files: FilesProvider::index,
            find_recent: FilesProvider::recent,
            answer: ANSWER,
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// For a menu that opens: the folders, and the files to search, as they were the last time. How
    /// they are now comes to `menu`.
    pub fn open(
        &self,
        menu: InboxSender<LauncherMsg>,
    ) -> (Vec<Folder>, Option<Arc<FilesProvider>>) {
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
        (state.folders.clone(), state.files.clone())
    }

    /// Ask each folder whether it is there, on a thread of its own. One that does not say so in
    /// time is left out until it does.
    fn read(&self, places: &Places) {
        let dirs = UserDirs::read(&places.config, &places.home);
        // Nothing is sent. It is closed once all have answered.
        let (asking, all_answered) = std::sync::mpsc::channel::<()>();
        {
            let mut state = self.state();
            for (_, path) in &dirs.0 {
                if state.asked.contains(path) {
                    continue;
                }
                let (asking, reader) = (asking.clone(), self.clone());
                let (asked, places) = (path.clone(), places.clone());
                let ask = move || {
                    reader.ask(asked, &places);
                    drop(asking);
                };
                let thread = std::thread::Builder::new().name("launcher-folder".into());
                if thread.spawn(ask).is_ok() {
                    state.asked.push(path.clone());
                }
            }
        }
        drop(asking);
        if all_answered.recv_timeout(self.answer) == Err(RecvTimeoutError::Timeout) {
            tracing::warn!("a folder of the user does not answer; the menu goes without it so far");
        }
        {
            let mut state = self.state();
            state.is_reading = false;
            state.dirs = dirs;
            state.there = std::mem::take(&mut state.answers);
            state.refresh();
        }
        self.index(places);
    }

    fn ask(&self, path: PathBuf, places: &Places) {
        let is_there = (self.is_there)(&path);
        let mut state = self.state();
        state.asked.retain(|asked| *asked != path);
        if !is_there {
            return;
        }
        if state.is_reading {
            state.answers.push(path);
            return;
        }
        // It is late.
        state.there.push(path);
        state.refresh();
        drop(state);
        self.index(places);
    }

    /// Read which files there are to search. Those of the recent list may be anywhere, also on a
    /// disk that hangs, so the menu has the others first.
    fn index(&self, places: &Places) {
        let mut state = self.state();
        if !state.indexing.start() {
            return;
        }
        loop {
            let searched = state.searched();
            drop(state);
            let found = (self.find_files)(&searched, &places.home);
            state = self.state();
            state.found = found;
            state.refresh_files();
            if !state.indexing.goes_on() {
                break;
            }
        }
        // While the folders are asked, those that are well are in `asked` too. The look ends with an
        // index of its own.
        if state.is_reading || !state.reading_recent.start() {
            return;
        }
        loop {
            let hung = state.asked.clone();
            drop(state);
            let recent = (self.find_recent)(&places.recent, &places.home, &hung);
            state = self.state();
            if state.is_reading {
                state.reading_recent.is_on = false;
                return;
            }
            state.recent = recent;
            state.refresh_files();
            if !state.reading_recent.goes_on() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use icedtea_ui::view::Inbox;
    use std::time::Instant;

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
            XDG_MUSIC_DIR=\"/media\"\nXDG_PICTURES_DIR=\"/\xff\"\nXDG_VIDEOS_DIR=\"/media/\"";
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

    /// More than any answer takes, however busy the machine is.
    const LONG: Duration = Duration::from_secs(60);

    struct Home {
        dir: tempfile::TempDir,
        reader: FolderReader,
    }

    impl Home {
        fn new(folders: &[&str]) -> Self {
            // Not a hidden one, as recent files in those are left out.
            let dir = tempfile::Builder::new().prefix("home").tempdir();
            let dir = dir.expect("a home");
            let places = Places {
                home: dir.path().join("home"),
                config: dir.path().join("config"),
                recent: dir.path().join("recent"),
            };
            std::fs::create_dir_all(&places.config).expect("a config");
            for folder in folders {
                std::fs::create_dir_all(places.home.join(folder)).expect("a folder");
            }
            let mut reader = FolderReader::new(Some(places));
            reader.answer = LONG;
            Self { dir, reader }
        }

        fn path(&self, path: &str) -> PathBuf {
            self.dir.path().join(path)
        }

        /// A menu that opens, until it has heard what `is_last` is true of.
        fn hear(&self, is_last: impl Fn(&LauncherMsg) -> bool) {
            let (inbox, menu) = Inbox::new().expect("an inbox");
            let _ = self.reader.open(menu);
            hear(&inbox, is_last);
        }

        /// Have these in the list of the recent files.
        fn use_lately(&self, files: &[&str]) {
            let lines = files.iter().map(|file| {
                let file = self.path(file);
                std::fs::write(&file, b"x").expect("a file");
                format!("<bookmark href=\"file://{}\"/>\n", file.display())
            });
            std::fs::write(self.path("recent"), lines.collect::<String>()).expect("a list");
        }

        /// A menu that opens: what it has at first, and what it is told until all is read.
        fn open(&self) -> (Vec<Folder>, Option<Vec<Folder>>, Arc<FilesProvider>) {
            let (inbox, menu) = Inbox::new().expect("an inbox");
            let (first, _) = self.reader.open(menu);
            let (mut folders, mut files) = (None, Vec::new());
            let start = Instant::now();
            loop {
                assert!(start.elapsed() < LONG, "nothing comes");
                let is_done = {
                    let state = self.reader.state();
                    !(state.is_reading || state.indexing.is_on || state.reading_recent.is_on)
                };
                while let Some(news) = inbox.try_recv() {
                    match news {
                        LauncherMsg::FoldersRead(read) => folders = Some(read),
                        LauncherMsg::FilesRead(read) => files.push(read),
                        other => panic!("{other:?}"),
                    }
                }
                // Those of the folders, and with the recent ones.
                if is_done && files.len() >= 2 {
                    return (first, folders, files.pop().expect("two"));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    fn hear(inbox: &Inbox<LauncherMsg>, is_last: impl Fn(&LauncherMsg) -> bool) {
        let start = Instant::now();
        while !inbox.try_recv().is_some_and(|news| is_last(&news)) {
            assert!(start.elapsed() < LONG, "nothing comes");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Whether the menu is told that it has these.
    fn has<'a>(expected: &'a [&str]) -> impl Fn(&LauncherMsg) -> bool + 'a {
        move |news| matches!(news, LauncherMsg::FoldersRead(read) if names(read) == expected)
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
        let hangs = |path: &Path| {
            if path.ends_with("Music") {
                ASKED.fetch_add(1, Ordering::SeqCst);
                loop {
                    std::thread::park();
                }
            }
            path.is_dir()
        };
        home.reader.is_there = hangs;
        let start = Instant::now();
        let (inbox, menu) = Inbox::<LauncherMsg>::new().expect("an inbox");
        assert!(home.reader.open(menu).0.is_empty());
        assert!(start.elapsed() < LONG, "it waited");
        drop(inbox);

        let mut home = Home::new(&["Documents", "Music"]);
        home.reader.is_there = hangs;
        home.reader.answer = Duration::from_millis(50);
        // That of the first home.
        while ASKED.swap(0, Ordering::SeqCst) == 0 {
            assert!(start.elapsed() < LONG, "it is not asked");
            std::thread::sleep(Duration::from_millis(5));
        }
        home.hear(has(&["Documents"]));
        for _ in 0..3 {
            let (_, then, _) = home.open();
            // It may take longer than that, and come back.
            assert!(then.is_none_or(|then| names(&then).iter().all(|name| *name == "Documents")));
        }
        assert_eq!(ASKED.load(Ordering::SeqCst), 1);
    }

    /// The menu that is open has it back as soon as it answers, and its files.
    // Mutation check: leave out `refresh` or `index` in `ask`.
    #[test]
    fn a_folder_that_answers_late_comes_to_the_open_menu() {
        use std::sync::atomic::{AtomicBool, Ordering};
        static HANGS: AtomicBool = AtomicBool::new(false);
        let mut home = Home::new(&["Documents", "Music"]);
        std::fs::write(home.path("home/Documents/letter.txt"), b"x").expect("a file");
        home.reader.is_there = |path| {
            while path.ends_with("Documents") && HANGS.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            path.is_dir()
        };
        home.hear(has(&["Documents", "Music"]));
        HANGS.store(true, Ordering::SeqCst);
        home.reader.answer = Duration::from_millis(50);
        let (inbox, menu) = Inbox::new().expect("an inbox");
        assert_eq!(names(&home.reader.open(menu).0), ["Documents", "Music"]);
        let count = |news: &LauncherMsg| match news {
            LauncherMsg::FilesRead(files) => Some(files.search("letter").len()),
            _ => None,
        };
        hear(&inbox, |news| count(news) == Some(0));
        HANGS.store(false, Ordering::SeqCst);
        hear(&inbox, has(&["Documents", "Music"]));
        hear(&inbox, |news| count(news) == Some(1));
    }

    /// Nobody else reads the files of a folder that comes while those of the others are read.
    // Mutation check: forget in `Work::start` that it is asked for.
    #[test]
    fn a_folder_that_comes_while_the_files_are_read_is_searched_too() {
        use std::sync::atomic::{AtomicBool, Ordering};
        static HANGS: AtomicBool = AtomicBool::new(true);
        static IS_READING: AtomicBool = AtomicBool::new(false);
        let mut home = Home::new(&["Documents", "Music"]);
        std::fs::write(home.path("home/Documents/letter.txt"), b"x").expect("a file");
        home.reader.answer = Duration::from_millis(50);
        home.reader.is_there = |path| {
            while path.ends_with("Documents") && HANGS.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            path.is_dir()
        };
        home.reader.find_files = |dirs, home| {
            IS_READING.store(true, Ordering::SeqCst);
            while HANGS.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            // The other one comes meanwhile.
            std::thread::sleep(Duration::from_millis(300));
            FilesProvider::index(dirs, home)
        };
        let (inbox, menu) = Inbox::new().expect("an inbox");
        let _ = home.reader.open(menu);
        while !IS_READING.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        HANGS.store(false, Ordering::SeqCst);
        hear(
            &inbox,
            |news| matches!(news, LauncherMsg::FilesRead(files) if files.search("letter").len() == 1),
        );
    }

    /// A recent file may be on a disk that hangs, in a folder of the user or elsewhere in the home.
    // Mutation checks: read the recent list before the menu has the other files; have a thread for
    // it each time; do not leave out what is below a folder that hangs.
    #[test]
    fn a_recent_file_on_a_disk_that_hangs_holds_up_nothing() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static HUNG: AtomicUsize = AtomicUsize::new(0);
        fn hang() -> ! {
            loop {
                std::thread::park();
            }
        }
        let mut home = Home::new(&["Documents", "Music", "nas"]);
        std::fs::write(home.path("home/Documents/letter 1"), b"x").expect("a file");
        home.use_lately(&["home/Music/letter 2", "home/nas/letter 3"]);
        home.reader.answer = Duration::from_millis(50);
        home.reader.is_there = |path| {
            if path.ends_with("Music") {
                hang();
            }
            path.is_dir()
        };
        let (_, _, files) = home.open();
        assert_eq!(files.search("letter 2").len(), 0, "it is not asked for");
        assert_eq!(files.search("letter").len(), 2);

        home.reader.find_recent = |_, _, _| {
            HUNG.fetch_add(1, Ordering::SeqCst);
            hang();
        };
        for count in 3..6 {
            let new = format!("home/Documents/letter {}", count + 1);
            std::fs::write(home.path(&new), b"x").expect("a file");
            // With the recent one of the last time.
            home.hear(|news| matches!(news, LauncherMsg::FilesRead(files) if files.search("letter").len() == count));
        }
        let start = Instant::now();
        while HUNG.load(Ordering::SeqCst) == 0 {
            assert!(start.elapsed() < LONG, "it is not read");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(HUNG.load(Ordering::SeqCst), 1);
    }

    /// Until a new look at the folders ends, the last one counts.
    // Mutation checks: forget what is there when the look starts, or take each answer as it comes;
    // read the recent files meanwhile, or go on with them.
    #[test]
    fn files_do_not_vanish_while_the_folders_are_asked() {
        use std::sync::atomic::{AtomicBool, Ordering};
        static HANGS: AtomicBool = AtomicBool::new(false);
        static HANGS_RECENT: AtomicBool = AtomicBool::new(true);
        static IS_READING: AtomicBool = AtomicBool::new(false);
        let mut home = Home::new(&["Documents/old", "Music"]);
        std::fs::write(home.path("home/Documents/letter"), b"x").expect("a file");
        home.use_lately(&["home/Documents/old/letter"]);
        let _ = home.open();
        HANGS.store(true, Ordering::SeqCst);
        // A read of the recent files that is to be done again, and ends while the folders are asked.
        home.reader.find_recent = |recent, home, hung| {
            IS_READING.store(true, Ordering::SeqCst);
            while HANGS_RECENT.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            FilesProvider::recent(recent, home, hung)
        };
        let places = home.reader.places.clone().expect("places");
        let (reader, its_places) = (home.reader.clone(), places.clone());
        let recent = std::thread::spawn(move || reader.index(&its_places));
        while !IS_READING.load(Ordering::SeqCst) {
            assert!(!recent.is_finished(), "it is not read");
            std::thread::sleep(Duration::from_millis(5));
        }
        home.reader.index(&places);
        home.reader.is_there = |path| {
            while path.ends_with("Documents") && HANGS.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            path.is_dir()
        };
        let (_inbox, menu) = Inbox::new().expect("an inbox");
        let _ = home.reader.open(menu);
        let start = Instant::now();
        while home.reader.state().answers.is_empty() {
            assert!(start.elapsed() < LONG, "none answers");
            std::thread::sleep(Duration::from_millis(5));
        }
        let count = || {
            let files = home.reader.state().files.clone();
            files.expect("files").search("letter").len()
        };
        HANGS_RECENT.store(false, Ordering::SeqCst);
        recent.join().expect("it ends");
        assert_eq!(count(), 2, "one that ends");
        assert!(!home.reader.state().reading_recent.is_on);
        IS_READING.store(false, Ordering::SeqCst);
        home.reader.index(&places);
        assert!(!IS_READING.load(Ordering::SeqCst), "none starts");
        assert_eq!(count(), 2);
        HANGS.store(false, Ordering::SeqCst);
    }

    /// The folders are the same, but not what is in them.
    // Mutation check: go by whether the folders are others.
    #[test]
    fn a_file_that_comes_while_the_files_are_read_is_found() {
        use std::sync::atomic::{AtomicBool, Ordering};
        static HAS_READ: AtomicBool = AtomicBool::new(false);
        static GOES_ON: AtomicBool = AtomicBool::new(false);
        let mut home = Home::new(&["Documents"]);
        home.reader.find_files = |dirs, home| {
            let files = FilesProvider::index(dirs, home);
            HAS_READ.store(true, Ordering::SeqCst);
            while !GOES_ON.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            files
        };
        let (inbox, menu) = Inbox::new().expect("an inbox");
        let _ = home.reader.open(menu);
        let start = Instant::now();
        while !HAS_READ.load(Ordering::SeqCst) {
            assert!(start.elapsed() < LONG, "none are read");
            std::thread::sleep(Duration::from_millis(5));
        }
        std::fs::write(home.path("home/Documents/letter"), b"x").expect("a file");
        home.reader
            .index(home.reader.places.as_ref().expect("places"));
        GOES_ON.store(true, Ordering::SeqCst);
        hear(
            &inbox,
            |news| matches!(news, LauncherMsg::FilesRead(files) if files.search("letter").len() == 1),
        );
    }

    /// A search finds files as soon as the menu is there.
    // Mutation check: do not keep them.
    #[test]
    fn a_menu_has_the_files_of_the_last_one() {
        let home = Home::new(&["Documents"]);
        std::fs::write(home.path("home/Documents/letter.txt"), b"x").expect("a file");
        let _ = home.open();
        let (_inbox, menu) = Inbox::new().expect("an inbox");
        let (_, files) = home.reader.open(menu);
        assert_eq!(files.expect("the last").search("letter").len(), 1);
    }

    #[test]
    fn a_folder_that_is_gone_is_known_by_its_error() {
        let home = Home::new(&["Music"]);
        let why = |path: &str| why_gone(&home.path(path).display().to_string(), LONG);
        assert!(why("home/Music").is_none());
        let gone = why("home/Videos").expect("it is not there");
        assert_eq!(gone.kind(), std::io::ErrorKind::NotFound);
    }
}
