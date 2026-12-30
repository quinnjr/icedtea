//! What is in a folder, and in which order.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::ffi::CStr;
use std::ffi::OsStr;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags};
use rustix::io::Errno;

use crate::kinds::{self, Kind};
use crate::names::Key;

/// By which an item is known within its folder, whatever its place there: its name.
pub type Id = Arc<OsStr>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum What {
    /// Or a link to one.
    Folder,
    File,
    /// A pipe, a socket or a device, or a link to one.
    Special,
    /// A link to nothing.
    Broken,
    /// It is not known, or not yet: a link that nobody has followed.
    Unknown,
}

/// What the disk says of an item, in the second pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Facts {
    pub bytes: u64,
    /// When its content was changed, in seconds since 1970.
    pub changed: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub id: Id,
    pub what: What,
    pub is_link: bool,
    pub facts: Option<Facts>,
}

impl Entry {
    /// Whether there may be something to open: a folder, or a file with a program for it.
    #[must_use]
    pub fn opens(&self) -> bool {
        !matches!(self.what, What::Special | What::Broken)
    }

    #[must_use]
    pub fn kind(&self) -> Kind {
        match self.what {
            What::Folder => kinds::FOLDER,
            What::File => kinds::of(&self.id),
            What::Special => kinds::SPECIAL,
            What::Broken => kinds::BROKEN,
            What::Unknown if self.is_link => kinds::LINK,
            What::Unknown => kinds::UNKNOWN,
        }
    }

    /// How large it is, which nobody knows of a folder.
    #[must_use]
    pub fn bytes(&self) -> Option<u64> {
        let facts = self.facts.filter(|_| self.what == What::File);
        facts.map(|facts| facts.bytes)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum By {
    Name,
    Changed,
    Type,
    Size,
}

impl By {
    pub const ALL: [By; 4] = [By::Name, By::Changed, By::Type, By::Size];

    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            By::Name => "Name",
            By::Changed => "Changed",
            By::Type => "Type",
            By::Size => "Size",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sorting {
    pub by: By,
    /// From the last to the first, folders first all the same.
    pub is_reversed: bool,
}

impl Default for Sorting {
    fn default() -> Self {
        Self::by(By::Name)
    }
}

impl Sorting {
    /// The way one wants it first: the newest and the largest at the top.
    #[must_use]
    pub fn by(by: By) -> Self {
        Self {
            by,
            is_reversed: matches!(by, By::Changed | By::Size),
        }
    }

    /// What a click on the head of `by` makes of it.
    #[must_use]
    pub fn clicked(self, by: By) -> Self {
        match self.by == by {
            true => Self {
                is_reversed: !self.is_reversed,
                ..self
            },
            false => Self::by(by),
        }
    }
}

/// A folder that was read, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Folder {
    entries: Vec<Entry>,
    pub sorting: Sorting,
    /// Without it more is on its way: there are all the names, but not all that is said of them.
    pub is_whole: bool,
    /// It has more items than are ever read.
    pub is_cut: bool,
    /// How many bytes are free where it is.
    pub free: Option<u64>,
}

impl Folder {
    #[must_use]
    pub fn new(mut entries: Vec<Entry>, sorting: Sorting) -> Self {
        sort(&mut entries, sorting);
        Self {
            entries,
            sorting,
            is_whole: true,
            is_cut: false,
            free: None,
        }
    }

    #[must_use]
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// The same in another order.
    #[must_use]
    pub fn sorted(&self, sorting: Sorting) -> Self {
        Self {
            free: self.free,
            is_whole: self.is_whole,
            is_cut: self.is_cut,
            ..Self::new(self.entries.clone(), sorting)
        }
    }

    #[must_use]
    pub fn place_of(&self, id: &OsStr) -> Option<usize> {
        self.entries.iter().position(|entry| &*entry.id == id)
    }

    #[must_use]
    pub fn get(&self, id: &OsStr) -> Option<&Entry> {
        self.place_of(id).map(|at| &self.entries[at])
    }
}

/// Say of `entries` what was `known` of them, until it is read again.
pub fn remember(entries: &mut [Entry], known: &Folder) {
    let known = known.entries.iter().map(|entry| (&*entry.id, entry));
    let known: HashMap<&OsStr, &Entry> = known.collect();
    for entry in entries {
        let Some(known) = known.get(&*entry.id) else {
            continue;
        };
        let is_same = known.is_link == entry.is_link;
        if is_same && (entry.what == What::Unknown || known.what == entry.what) {
            (entry.what, entry.facts) = (known.what, known.facts);
        }
    }
}

fn sort(entries: &mut Vec<Entry>, sorting: Sorting) {
    let taken = std::mem::take(entries);
    let mut keyed: Vec<(Key, Entry)> = taken
        .into_iter()
        .map(|entry| (Key::of(&entry.id), entry))
        .collect();
    keyed.sort_unstable_by(|(a_key, a), (b_key, b)| {
        let is_file = |entry: &Entry| entry.what != What::Folder;
        let by = match sorting.by {
            By::Name => Ordering::Equal,
            By::Changed => {
                let changed = |entry: &Entry| entry.facts.map(|facts| facts.changed);
                changed(a).cmp(&changed(b))
            }
            By::Type => a.kind().name.cmp(b.kind().name),
            By::Size => a.bytes().cmp(&b.bytes()),
        };
        let name = a_key.cmp(b_key).then_with(|| a.id.cmp(&b.id));
        // Only what is asked for is turned around, and names among equals are not.
        let order = match (sorting.by, sorting.is_reversed) {
            (By::Name, true) => name.reverse(),
            (_, true) => by.reverse().then(name),
            (_, false) => by.then(name),
        };
        is_file(a).cmp(&is_file(b)).then(order)
    });
    entries.extend(keyed.into_iter().map(|(_, entry)| entry));
}

/// Why there is nothing to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// It is not there, or it is no folder. This is the nearest one above it that is.
    Gone(PathBuf),
    /// In words for the user.
    Refused(String),
}

/// How many items are read of a folder. A disk that has no end of them would fill the memory.
pub const MOST_READ: usize = 2_000_000;

/// The items of a folder, by their names.
#[derive(Debug, PartialEq, Eq)]
pub struct Names {
    pub entries: Vec<Entry>,
    /// There are more than were to be read.
    pub is_cut: bool,
}

/// Read the names in the folder at `path`, and what they are, but for links: one that leads to a
/// disk that is gone would hold up all others. What is hidden is left out.
/// `go_on` is told with each how many there are so far, and says whether anybody still wants them:
/// `None` if not. No more than `most` are read, with those that are hidden.
pub fn read_names(
    path: &Path,
    most: usize,
    mut go_on: impl FnMut(usize) -> bool,
) -> Result<Option<Names>, Failure> {
    let failure = |err: Errno| match err {
        Errno::NOENT | Errno::NOTDIR => Failure::Gone(nearest_above(path)),
        Errno::ACCESS | Errno::PERM => {
            Failure::Refused("You are not allowed to look into this folder.".to_owned())
        }
        err => Failure::Refused(format!("This folder cannot be read: {}.", in_words(err))),
    };
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let folder = rustix::fs::open(path, flags, Mode::empty()).map_err(failure)?;
    let mut entries = Vec::new();
    let (mut read, mut is_cut) = (0, false);
    for entry in Dir::read_from(&folder).map_err(failure)? {
        let entry = entry.map_err(failure)?;
        let name = entry.file_name().to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        if read == most {
            is_cut = true;
            break;
        }
        read += 1;
        if !go_on(entries.len()) {
            return Ok(None);
        }
        if name.starts_with(b".") {
            continue;
        }
        let file_type = type_of(&folder, entry.file_name(), entry.file_type());
        entries.push(Entry {
            id: Arc::from(OsStr::from_bytes(name)),
            what: what(file_type),
            is_link: file_type == FileType::Symlink,
            facts: None,
        });
    }
    Ok(Some(Names { entries, is_cut }))
}

/// What `name` is in `folder`, which `said` so with the name. Not every file system does. No link
/// is followed for it.
fn type_of(folder: impl AsFd, name: &CStr, said: FileType) -> FileType {
    if said != FileType::Unknown {
        return said;
    }
    let stat = rustix::fs::statat(folder, name, AtFlags::SYMLINK_NOFOLLOW);
    stat.map_or(said, |stat| FileType::from_raw_mode(stat.st_mode))
}

/// Of which items there is something to be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    /// What is on the disk of the folder itself.
    Near,
    /// Folders, which another disk may be mounted on, and links. Any of them may never answer.
    Far,
}

impl Part {
    #[must_use]
    pub fn has(self, entry: &Entry) -> bool {
        let is_far = entry.is_link || entry.what == What::Folder;
        is_far == (self == Part::Far)
    }
}

/// Read sizes and dates of `part` of `entries`, which are in the folder at `path`, and what links
/// lead to. `None` once `go_on` says no.
pub fn read_facts(
    path: &Path,
    entries: &mut [Entry],
    part: Part,
    mut go_on: impl FnMut() -> bool,
) -> Option<()> {
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
    // Whatever became of it: there are the names.
    let Ok(folder) = rustix::fs::open(path, flags, Mode::empty()) else {
        return Some(());
    };
    // Links last, as they lead anywhere.
    for is_link in [false, true] {
        let entries = entries.iter_mut().filter(|entry| part.has(entry));
        let entries = entries.filter(|entry| entry.is_link == is_link);
        for entry in entries {
            if !go_on() {
                return None;
            }
            let mut stat = rustix::fs::statat(&folder, &*entry.id, AtFlags::empty());
            if entry.is_link {
                entry.what = match &stat {
                    Ok(stat) => what(FileType::from_raw_mode(stat.st_mode)),
                    Err(err) => not_followed(*err),
                };
                if stat.is_err() {
                    stat = rustix::fs::statat(&folder, &*entry.id, AtFlags::SYMLINK_NOFOLLOW);
                }
            }
            entry.facts = stat.ok().map(|stat| Facts {
                bytes: u64::try_from(stat.st_size).unwrap_or(0),
                changed: stat.st_mtime,
            });
        }
    }
    Some(())
}

/// How many bytes the user can still write where `path` is.
#[must_use]
pub fn free(path: &Path) -> Option<u64> {
    let stat = rustix::fs::statvfs(path).ok()?;
    stat.f_bavail.checked_mul(stat.f_frsize)
}

fn what(file: FileType) -> What {
    match file {
        FileType::Directory => What::Folder,
        FileType::RegularFile => What::File,
        FileType::Symlink | FileType::Unknown => What::Unknown,
        _ => What::Special,
    }
}

/// What a link is that cannot be followed.
fn not_followed(why: Errno) -> What {
    match why {
        Errno::NOENT | Errno::NOTDIR | Errno::LOOP => What::Broken,
        // It may lead somewhere all the same, as into a folder of another user.
        _ => What::Unknown,
    }
}

/// The nearest folder above `path` that is there.
fn nearest_above(path: &Path) -> PathBuf {
    let mut above = path.ancestors().skip(1);
    above
        .find(|above| above.is_dir())
        .unwrap_or(Path::new("/"))
        .to_path_buf()
}

/// What the system calls `err`, without its number.
fn in_words(err: Errno) -> String {
    let text = std::io::Error::from(err).to_string();
    let text = text.split(" (os error").next().unwrap_or_default();
    text.to_lowercase()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn entry(name: &str, what: What, bytes: u64, changed: i64) -> Entry {
        Entry {
            id: Arc::from(OsStr::new(name)),
            what,
            is_link: false,
            facts: Some(Facts { bytes, changed }),
        }
    }

    fn names(folder: &Folder) -> Vec<&str> {
        let all = folder.entries().iter();
        all.map(|entry| entry.id.to_str().expect("text")).collect()
    }

    // Mutation checks: turn the folders around too, or the names among equals; leave folders
    // among the files.
    #[test]
    fn folders_come_first_in_every_order() {
        use What::{File, Folder as Dir};
        let all = vec![
            entry("b10.txt", File, 5, 30),
            entry("b9.txt", File, 5, 10),
            entry("a.png", File, 9, 20),
            entry("z", Dir, 4096, 40),
            entry("y", Dir, 1, 50),
        ];
        let of = |by, is_reversed| {
            let folder = Folder::new(all.clone(), Sorting { by, is_reversed });
            names(&folder).join(" ")
        };
        assert_eq!(of(By::Name, false), "y z a.png b9.txt b10.txt");
        assert_eq!(of(By::Name, true), "z y b10.txt b9.txt a.png");
        assert_eq!(of(By::Changed, true), "y z b10.txt a.png b9.txt");
        assert_eq!(of(By::Type, false), "y z a.png b9.txt b10.txt");
        assert_eq!(of(By::Size, true), "y z a.png b9.txt b10.txt");
        assert_eq!(of(By::Size, false), "y z b9.txt b10.txt a.png");
        let first = Sorting::default().clicked(By::Size);
        assert!(first.is_reversed && !first.clicked(By::Size).is_reversed);
    }

    /// Links are what they lead to, a name need be no text, and a pipe is not waited for.
    // Mutation checks: do not follow links, or follow them for the names; leave out `Broken`;
    // take the names for text.
    #[test]
    fn a_folder_is_read_as_it_is() {
        use rustix::fs::{CWD, mknodat};
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().expect("a directory");
        let at = |name: &str| dir.path().join(name);
        std::fs::create_dir(at("sub")).expect("made");
        std::fs::write(at("file.txt"), "12345").expect("written");
        std::fs::write(at(".hidden"), "").expect("written");
        std::fs::write(dir.path().join(OsStr::from_bytes(b"caf\xe9")), "").expect("written");
        symlink("sub", at("to-sub")).expect("linked");
        symlink("nowhere", at("to-nothing")).expect("linked");
        mknodat(CWD, at("pipe"), FileType::Fifo, Mode::RWXU, 0).expect("made");
        let mut all = read_names(dir.path(), 9, |_| true)
            .expect("read")
            .expect("wanted")
            .entries;
        // Also where the disk does not say it with the name.
        let folder = std::fs::File::open(dir.path()).expect("opened");
        let of = |name| type_of(&folder, name, FileType::Unknown);
        assert_eq!(of(c"to-sub"), FileType::Symlink);
        assert_eq!(of(c"sub"), FileType::Directory);
        assert_eq!(of(c"gone"), FileType::Unknown);
        // No link is followed for the names, nor for what is near.
        let links = |all: &[Entry]| {
            let links = all.iter().filter(|entry| entry.is_link);
            links.map(|entry| entry.what).collect::<Vec<_>>()
        };
        assert_eq!(links(&all), [What::Unknown; 2]);
        read_facts(dir.path(), &mut all, Part::Near, || true).expect("wanted");
        assert_eq!(links(&all), [What::Unknown; 2]);
        let facts = |all: &[Entry]| all.iter().filter(|entry| entry.facts.is_some()).count();
        assert_eq!(facts(&all), 3, "the files and the pipe");
        read_facts(dir.path(), &mut all, Part::Far, || true).expect("wanted");
        assert_eq!(facts(&all), 6);
        let folder = Folder::new(all, Sorting::default());
        let all = folder.entries().iter();
        let all: Vec<_> = all.map(|e| (e.id.as_bytes(), e.what, e.is_link)).collect();
        assert_eq!(
            all,
            [
                (&b"sub"[..], What::Folder, false),
                (b"to-sub", What::Folder, true),
                (b"caf\xe9", What::File, false),
                (b"file.txt", What::File, false),
                (b"pipe", What::Special, false),
                (b"to-nothing", What::Broken, true),
            ]
        );
        assert_eq!(
            folder.get(OsStr::new("file.txt")).and_then(Entry::bytes),
            Some(5)
        );
        assert_eq!(folder.get(OsStr::new("sub")).and_then(Entry::bytes), None);
        assert!(free(dir.path()).is_some());
    }

    // Mutation check: take every link that cannot be followed for a broken one.
    #[test]
    fn a_link_that_may_not_be_followed_is_not_broken() {
        let kind = |why| {
            let link = Entry {
                is_link: true,
                ..entry("link", not_followed(why), 0, 0)
            };
            link.kind().name
        };
        assert_eq!(kind(Errno::NOENT), "Broken link");
        assert_eq!(kind(Errno::LOOP), "Broken link");
        assert_eq!(kind(Errno::ACCESS), "Link");
        assert_eq!(kind(Errno::STALE), "Link");
    }

    // Mutation check: go only one up.
    #[test]
    fn one_that_is_gone_leads_to_what_is_left() {
        let dir = tempfile::tempdir().expect("a directory");
        let gone = read_names(&dir.path().join("a/b/c"), 9, |_| true);
        assert_eq!(gone, Err(Failure::Gone(dir.path().to_path_buf())));
        std::fs::write(dir.path().join("file"), "").expect("written");
        let file = read_names(&dir.path().join("file"), 9, |_| true);
        assert_eq!(file, Err(Failure::Gone(dir.path().to_path_buf())));
    }

    /// One that nobody waits for any more is given up.
    // Mutation checks: ask only at the end, or only with those that are not hidden.
    #[test]
    fn reading_ends_when_it_is_no_longer_wanted() {
        let dir = tempfile::tempdir().expect("a directory");
        for at in 0..5 {
            std::fs::write(dir.path().join(format!(".{at}")), "").expect("written");
        }
        let mut told = Vec::new();
        let read = read_names(dir.path(), 9, |count| {
            told.push(count);
            false
        });
        assert_eq!((read, told), (Ok(None), vec![0]));
        std::fs::write(dir.path().join("a"), "").expect("written");
        let mut all = vec![entry("a", What::File, 0, 0)];
        assert_eq!(read_facts(dir.path(), &mut all, Part::Near, || false), None);
    }

    /// What is read again is where it was until then, and says what it said.
    // Mutation check: take what is known of a file for a folder of its name.
    #[test]
    fn what_was_known_is_said_until_it_is_read_again() {
        let mut link = entry("link", What::Folder, 1, 2);
        link.is_link = true;
        let known = vec![
            link,
            entry("a", What::File, 3, 4),
            entry("b", What::File, 5, 6),
        ];
        let known = Folder::new(known, Sorting::default());
        let unread = |name, what, is_link| Entry {
            is_link,
            facts: None,
            ..entry(name, what, 0, 0)
        };
        let mut now = vec![
            unread("link", What::Unknown, true),
            unread("a", What::File, false),
            unread("b", What::Folder, false),
            unread("c", What::File, false),
        ];
        remember(&mut now, &known);
        let of = |entry: &Entry| (entry.what, entry.facts.map(|facts| facts.bytes));
        assert_eq!(
            now.iter().map(of).collect::<Vec<_>>(),
            [
                (What::Folder, Some(1)),
                (What::File, Some(3)),
                (What::Folder, None),
                (What::File, None)
            ]
        );
    }

    /// A disk can say that there is no end of them.
    // Mutation check: count only those that are not hidden.
    #[test]
    fn no_more_is_read_than_there_is_room_for() {
        let dir = tempfile::tempdir().expect("a directory");
        for name in ["a", "b", ".c", ".d"] {
            std::fs::write(dir.path().join(name), "").expect("written");
        }
        let read = |most| {
            let names = read_names(dir.path(), most, |_| true).expect("read");
            names.expect("wanted")
        };
        assert_eq!((read(4).entries.len(), read(4).is_cut), (2, false));
        assert!(read(3).is_cut && !read(3).entries.is_empty());
        assert_eq!((read(0).entries.len(), read(0).is_cut), (0, true));
    }
}
