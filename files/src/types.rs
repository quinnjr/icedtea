//! What type a file is, and whether a program for it could run it.
//!
//! The type is by the name, as everywhere on this desktop, from the lists that programs add to
//! (`mime/globs2` of the shared MIME-info). Where the name says nothing, and whether it can be
//! run, is by the first bytes of it.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use rustix::fs::{FileType, Mode, OFlags};
use rustix::io::Errno;

/// The largest list that is read. The usual one has 40 KiB.
const MOST_BYTES: u64 = 4 << 20;

/// How much of a file is read.
const HEAD: usize = 4096;

/// What programs and scripts are called, in small letters, that something installed could run: Wine,
/// Java, Flatpak or a shell.
const RUN: &[&str] = &[
    "appimage",
    "appinstaller",
    "application",
    "appx",
    "appxbundle",
    "bash",
    "bat",
    "chm",
    "class",
    "cmd",
    "com",
    "cpl",
    "csh",
    "deb",
    "desktop",
    "exe",
    "fish",
    "flatpak",
    "flatpakref",
    "flatpakrepo",
    "gadget",
    "hta",
    "inf",
    "jar",
    "jnlp",
    "js",
    "jse",
    "ksh",
    "lnk",
    "love",
    "lua",
    "msc",
    "msi",
    "msix",
    "msixbundle",
    "msp",
    "mst",
    "php",
    "pif",
    "pl",
    "ps1",
    "psm1",
    "py",
    "pyc",
    "pyo",
    "pyw",
    "pyz",
    "pyzw",
    "rb",
    "reg",
    "rpm",
    "run",
    "scr",
    "sct",
    "sh",
    "snap",
    "tcl",
    "url",
    "vb",
    "vbe",
    "vbs",
    "wsc",
    "wsf",
    "wsh",
    "xll",
    "zsh",
];

/// The types that names have.
#[derive(Debug, Default)]
pub struct Types {
    /// By a whole name in small letters, as "makefile".
    names: HashMap<String, (u32, String)>,
    /// By what is after a dot, in small letters.
    endings: HashMap<String, (u32, String)>,
    /// The same, of those that mind the case, as "C".
    exact: HashMap<String, (u32, String)>,
    /// What else a type is: a script is a text.
    parents: HashMap<String, Vec<String>>,
    /// Other names of a type.
    aliases: HashMap<String, Vec<String>>,
}

impl Types {
    /// From `mime` in each of `dirs`, those of the first before the others.
    #[must_use]
    pub fn read(dirs: &[PathBuf]) -> Self {
        let mut types = Self::default();
        for dir in dirs {
            let list = |name: &str| text_of(&dir.join("mime").join(name)).unwrap_or_default();
            types.add_globs(&list("globs2"));
            for line in list("subclasses").lines() {
                if let Some((child, parent)) = line.split_once(' ') {
                    let parents = types.parents.entry(child.to_owned()).or_default();
                    parents.push(parent.to_owned());
                }
            }
            for line in list("aliases").lines() {
                if let Some((alias, name)) = line.split_once(' ') {
                    let aliases = types.aliases.entry(name.to_owned()).or_default();
                    aliases.push(alias.to_owned());
                }
            }
        }
        types
    }

    /// Lines of a weight, a type, a pattern and flags. Of patterns only those are known that all
    /// but a few have: an ending or a whole name.
    fn add_globs(&mut self, text: &str) {
        for line in text.lines().filter(|line| !line.starts_with('#')) {
            let mut parts = line.split(':');
            let (Some(weight), Some(name), Some(glob)) = (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let Ok(weight) = weight.parse::<u32>() else {
                continue;
            };
            let minds_case = parts.any(|flags| flags.split(',').any(|flag| flag == "cs"));
            let has_pattern = |text: &str| text.contains(['*', '?', '[']);
            let (list, key) = match glob.strip_prefix("*.") {
                Some(ending) if has_pattern(ending) => continue,
                Some(ending) if minds_case => (&mut self.exact, ending.to_owned()),
                Some(ending) => (&mut self.endings, ending.to_lowercase()),
                None if has_pattern(glob) => continue,
                None => (&mut self.names, glob.to_lowercase()),
            };
            let is_better = list.get(&key).is_none_or(|(other, _)| weight > *other);
            if is_better && !key.is_empty() {
                list.insert(key, (weight, name.to_owned()));
            }
        }
    }

    /// By the whole name, or else by the longest ending that there is a type for.
    #[must_use]
    pub fn by_name(&self, name: &OsStr) -> Option<&str> {
        // Endings are ASCII nearly always, whatever is before them.
        let name = &*name.to_string_lossy();
        let small = name.to_lowercase();
        if let Some((_, of)) = self.names.get(&small) {
            return Some(of);
        }
        // What begins with a dot is hidden, and has no ending for that.
        let dots = name.match_indices('.').filter(|(at, _)| *at > 0);
        dots.map(|(at, _)| &name[at + 1..]).find_map(|ending| {
            let of = self.exact.get(ending);
            let of = of.or_else(|| self.endings.get(&ending.to_lowercase()));
            of.map(|(_, name)| &**name)
        })
    }

    /// `of` and all that it is as well, the nearest first.
    #[must_use]
    pub fn all_of(&self, of: &str) -> Vec<String> {
        let mut all = vec![of.to_owned()];
        let mut at = 0;
        // Two can be each other's parents in a list that is wrong.
        while let Some(of) = all.get(at).cloned()
            && at < 32
        {
            let aliases = self.aliases.get(&of).into_iter().flatten();
            let parents = self.parents.get(&of).into_iter().flatten();
            for also in aliases.chain(parents) {
                if !all.contains(also) {
                    all.push(also.clone());
                }
            }
            at += 1;
        }
        let is_text = all.iter().any(|of| of.starts_with("text/"));
        if is_text && !all.iter().any(|of| of == "text/plain") {
            all.push("text/plain".to_owned());
        }
        // That is every file, and says nothing.
        all.retain(|of| of != "application/octet-stream");
        all
    }
}

/// A list that programs share, as far as it is text: what one of them has written wrongly is no
/// reason to do without the rest. Of one that is too large it is the lines that fit.
pub(crate) fn text_of(path: &Path) -> Option<String> {
    let not_read = |why: &dyn std::fmt::Display| {
        tracing::warn!(path = %path.display(), %why, "cannot read this list");
    };
    let file = match open_file(path) {
        Ok(file) => file,
        Err(NotOpen::Error(Errno::NOENT | Errno::NOTDIR)) => return None,
        Err(NotOpen::Error(err)) => {
            not_read(&err);
            return None;
        }
        Err(NotOpen::Folder | NotOpen::Special) => {
            not_read(&"it is no file");
            return None;
        }
    };
    let mut bytes = Vec::new();
    if let Err(err) = file.take(MOST_BYTES).read_to_end(&mut bytes) {
        not_read(&err);
        return None;
    }
    if bytes.len() as u64 == MOST_BYTES {
        not_read(&"it is too large for all of it");
        let end = bytes.iter().rposition(|byte| *byte == b'\n');
        bytes.truncate(end.map_or(0, |end| end + 1));
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// What there is at a path that is to be opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Found {
    Folder,
    /// Its types, the nearest first, and whether something could run it.
    File {
        types: Vec<String>,
        can_run: bool,
        /// The name of what a link leads to, if it is another.
        leads_to: Option<String>,
    },
    /// Why not, after its name.
    Not(&'static str),
}

/// Look at what is at `path`, and into it if it is a file. Nothing else is opened: a pipe would
/// not answer, and a device can do anything.
///
/// Of a link it is what that leads to, by its own name: `photo.png` may lead to `setup.exe`.
#[must_use]
pub fn look_at(path: &Path, types: &Types) -> Found {
    let mut file = match open_file(path) {
        Ok(file) => file,
        Err(NotOpen::Folder) => return Found::Folder,
        Err(NotOpen::Special) => return Found::Not("is no file that can be opened."),
        Err(NotOpen::Error(Errno::NOENT | Errno::NOTDIR | Errno::LOOP)) => {
            return Found::Not("is not there any more, or leads to nothing.");
        }
        Err(NotOpen::Error(Errno::ACCESS | Errno::PERM)) => {
            return Found::Not("may not be read by you.");
        }
        Err(NotOpen::Error(_)) => return Found::Not("cannot be read."),
    };
    let mut head = vec![0; HEAD];
    let mut length = 0;
    while length < HEAD {
        match file.read(&mut head[length..]) {
            Ok(0) => break,
            Ok(more) => length += more,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return Found::Not("cannot be read."),
        }
    }
    let Ok(real) = std::fs::canonicalize(path) else {
        return Found::Not("is not there any more, or leads to nothing.");
    };
    let name = real.file_name().unwrap_or_default();
    let (types, can_run) = kind_of(name, &head[..length], types);
    // Whoever has it goes by the name that it is given.
    let can_run = can_run || is_named_to_run(path.file_name().unwrap_or_default());
    let is_link = std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_symlink());
    let is_other = is_link && path.file_name() != Some(name);
    Found::File {
        types,
        can_run,
        leads_to: is_other.then(|| crate::names::shown(name)),
    }
}

enum NotOpen {
    Folder,
    Special,
    Error(Errno),
}

/// Open the file at `path`, if it is one, before and after.
fn open_file(path: &Path) -> Result<std::fs::File, NotOpen> {
    let check = |mode| match FileType::from_raw_mode(mode) {
        FileType::RegularFile => Ok(()),
        FileType::Directory => Err(NotOpen::Folder),
        _ => Err(NotOpen::Special),
    };
    check(rustix::fs::stat(path).map_err(NotOpen::Error)?.st_mode)?;
    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let file = rustix::fs::open(path, flags, Mode::empty()).map_err(NotOpen::Error)?;
    check(rustix::fs::fstat(&file).map_err(NotOpen::Error)?.st_mode)?;
    Ok(file.into())
}

fn is_named_to_run(name: &OsStr) -> bool {
    // Windows leaves out what is after the last letter: `a.exe. `.
    let name = name.to_string_lossy().to_lowercase();
    let name = name.trim_end_matches(['.', ' ']);
    name.rsplit_once('.')
        .is_some_and(|(_, ending)| RUN.contains(&ending))
}

/// The types of a file of this name that begins with `head`, and whether something could run it.
fn kind_of(name: &OsStr, head: &[u8], types: &Types) -> (Vec<String>, bool) {
    let (inside, runs) = by_content(head);
    let of = match (types.by_name(name), inside) {
        // One that is somewhere else than with the programs is only looked at.
        (Some("application/x-desktop"), _) | (_, Some("application/x-desktop")) => "text/plain",
        (Some(of), _) => of,
        (None, Some(of)) => of,
        (None, None) if is_text(head) => "text/plain",
        (None, None) => "application/octet-stream",
    };
    (types.all_of(of), runs || is_named_to_run(name))
}

/// What begins like this, if that says it, and whether it is a program or a script.
fn by_content(head: &[u8]) -> (Option<&'static str>, bool) {
    let is_at = |at: usize, what: &[u8]| head.get(at..at + what.len()) == Some(what);
    let first_line = || {
        let lines = head.split(|byte| *byte == b'\n').map(<[u8]>::trim_ascii);
        let mut lines = lines.filter(|line| !line.is_empty() && !line.starts_with(b"#"));
        lines.next().unwrap_or_default()
    };
    let after_mark = head.strip_prefix(b"\xef\xbb\xbf").unwrap_or(head);
    if is_at(0, b"\x7fELF") {
        return match is_at(8, b"AI") {
            true => (Some("application/vnd.appimage"), true),
            false => (Some("application/x-executable"), true),
        };
    }
    if after_mark.starts_with(b"#!") {
        return (Some("application/x-shellscript"), true);
    }
    for (what, of) in [
        (&b"MZ"[..], "application/vnd.microsoft.portable-executable"),
        (b"L\0\0\0\x01\x14\x02\0", "application/x-ms-shortcut"),
        (b"\xca\xfe\xba\xbe", "application/x-java"),
    ] {
        if is_at(0, what) {
            return (Some(of), true);
        }
    }
    if is_at(0, b"PK\x03\x04") {
        return match is_at(30, b"META-INF/") {
            true => (Some("application/java-archive"), true),
            false => (Some("application/zip"), false),
        };
    }
    match first_line() {
        b"[Desktop Entry]" => return (Some("application/x-desktop"), true),
        b"[Flatpak Ref]" => return (Some("application/vnd.flatpak.ref"), true),
        b"[Flatpak Repo]" => return (Some("application/vnd.flatpak.repo"), true),
        _ => {}
    }
    for (at, what, of) in [
        (0, &b"%PDF-"[..], "application/pdf"),
        (0, b"\x89PNG\r\n\x1a\n", "image/png"),
        (0, b"\xff\xd8\xff", "image/jpeg"),
        (0, b"GIF8", "image/gif"),
        (8, b"WEBP", "image/webp"),
        (0, b"\x1f\x8b", "application/gzip"),
        (0, b"\xfd7zXZ\0", "application/x-xz"),
        (0, b"7z\xbc\xaf\x27\x1c", "application/x-7z-compressed"),
        (0, b"OggS", "audio/ogg"),
        (0, b"fLaC", "audio/flac"),
        (0, b"ID3", "audio/mpeg"),
        (4, b"ftyp", "video/mp4"),
        (0, b"\x1a\x45\xdf\xa3", "video/x-matroska"),
    ] {
        if is_at(at, what) {
            return (Some(of), false);
        }
    }
    (None, false)
}

/// Is it text, as far as it was read? The last letter may be cut.
fn is_text(head: &[u8]) -> bool {
    let is_valid = match std::str::from_utf8(head) {
        Ok(_) => true,
        Err(err) => err.error_len().is_none(),
    };
    is_valid && !head.contains(&0)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn types() -> Types {
        let mut types = Types::default();
        types.add_globs(
            "# a comment\n50:image/png:*.png\n50:application/gzip:*.gz\n\
             50:application/x-compressed-tar:*.tar.gz\n50:text/x-csrc:*.c\n\
             50:text/x-c++src:*.C:cs\n50:text/x-makefile:makefile\n40:text/plain:*.txt\n\
             50:application/x-desktop:*.desktop\n10:text/x-worse:*.txt\n\
             50:application/x-shellscript:*.sh\n50:application/x-ms-dos-executable:*.exe\n\
             50:application/x-old:*.[0-9]\nnonsense\nx:y:z\n",
        );
        let script = "application/x-shellscript".to_owned();
        let parents = ["application/x-executable", "text/plain"].map(str::to_owned);
        types.parents.insert(script, parents.into());
        types
    }

    /// A list with something wrong in it is read all the same.
    // Mutation checks: want all of it to be text; keep the line that was cut.
    #[test]
    fn a_list_counts_as_far_as_it_is_text() {
        let dir = tempfile::tempdir().expect("a directory");
        let list = dir.path().join("list");
        std::fs::write(&list, b"# caf\xe9\nimage/png=view\n").expect("written");
        let text = text_of(&list).expect("a list");
        assert_eq!(text.lines().nth(1), Some("image/png=view"));
        let mut large = b"a=b\n".repeat(MOST_BYTES as usize / 4 - 1);
        large.extend(b"cut=off\n");
        std::fs::write(&list, large).expect("written");
        assert!(text_of(&list).is_some_and(|text| text.ends_with("a=b\n")));
        assert_eq!(text_of(dir.path()), None);
        assert_eq!(text_of(&dir.path().join("none")), None);
    }

    // Mutation checks: take the shortest ending; let the last line win; mind no case.
    #[test]
    fn a_name_has_the_type_of_its_longest_ending() {
        let types = types();
        let of = |name: &str| types.by_name(OsStr::new(name));
        assert_eq!(of("a.b.PNG"), Some("image/png"));
        assert_eq!(of("a.tar.gz"), Some("application/x-compressed-tar"));
        assert_eq!(of("a.b.gz"), Some("application/gzip"));
        assert_eq!(of("a.c"), Some("text/x-csrc"));
        assert_eq!(of("a.C"), Some("text/x-c++src"));
        assert_eq!(of("Makefile"), Some("text/x-makefile"));
        assert_eq!(of("a.txt"), Some("text/plain"));
        // A letter that is longer when it is small.
        assert_eq!(of("\u{130}.png"), Some("image/png"));
        use std::os::unix::ffi::OsStrExt as _;
        let latin = OsStr::from_bytes(b"caf\xe9.png");
        assert_eq!(types.by_name(latin), Some("image/png"));
        for none in [".png", "png", "a.", "a.1", ""] {
            assert_eq!(of(none), None, "{none}");
        }
    }

    // Mutation checks: leave out the parents; keep what every file is; go round for ever.
    #[test]
    fn a_type_is_also_what_it_comes_from() {
        let mut types = types();
        let script = types.all_of("application/x-shellscript");
        assert_eq!(
            script,
            [
                "application/x-shellscript",
                "application/x-executable",
                "text/plain"
            ]
        );
        assert_eq!(types.all_of("text/x-csrc"), ["text/x-csrc", "text/plain"]);
        assert!(types.all_of("application/octet-stream").is_empty());
        let mut link = |a: &str, b: &str| types.parents.insert(a.into(), vec![b.into()]);
        link("a/a", "a/b");
        link("a/b", "a/a");
        assert_eq!(types.all_of("a/a"), ["a/a", "a/b"]);
    }

    // Mutation checks: go by the name alone; by the content alone; open an entry as a program.
    #[test]
    fn what_could_run_is_known_by_its_content_and_its_name() {
        let types = types();
        let of = |name: &str, head: &[u8]| {
            let (types, can_run) = kind_of(OsStr::new(name), head, &types);
            (types.first().cloned().unwrap_or_default(), can_run)
        };
        let is = |of: &str, can_run| (of.to_owned(), can_run);
        assert_eq!(of("a.png", b"\x89PNG\r\n\x1a\n"), is("image/png", false));
        assert_eq!(of("a.png", b"MZ\x90"), is("image/png", true));
        assert_eq!(of("a", b"\x89PNG\r\n\x1a\n"), is("image/png", false));
        assert_eq!(of("a", b"\x7fELF"), is("application/x-executable", true));
        assert_eq!(
            of("a", b"#!/bin/sh\n"),
            is("application/x-shellscript", true)
        );
        assert_eq!(of("a", "gr\u{fc}n".as_bytes()), is("text/plain", false));
        assert_eq!(of("a", b"\0\x01"), is("", false));
        assert_eq!(of("a.desktop", b"x"), is("text/plain", true));
        assert_eq!(of("a", b"# x\n[Desktop Entry]\n"), is("text/plain", true));
        for name in [
            "a.scr", "a.js", "a.chm", "a.CMD", "a.vbs", "a.ps1", "a.url", "a.pif", "a.jar",
            "a.exe. ",
        ] {
            assert!(of(name, b"x").1, "{name}");
        }
    }

    /// A link is what it leads to, and what is no file is not opened.
    // Mutation checks: go by the link's name; by the target's alone; open a pipe.
    #[test]
    fn a_link_is_what_it_leads_to() {
        use rustix::fs::{CWD, mknodat};
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().expect("a directory");
        let at = |name: &str| dir.path().join(name);
        let types = types();
        std::fs::write(at("setup.exe"), "x").expect("written");
        std::fs::write(at("note.txt"), "x").expect("written");
        symlink("setup.exe", at("photo.png")).expect("linked");
        symlink("note.txt", at("note.bat")).expect("linked");
        symlink("nowhere", at("gone.txt")).expect("linked");
        symlink(".", at("here")).expect("linked");
        mknodat(CWD, at("pipe"), FileType::Fifo, Mode::RWXU, 0).expect("made");
        let of = |name: &str| look_at(&at(name), &types);
        let file = |of: &str, can_run, leads_to: Option<&str>| Found::File {
            types: vec![of.to_owned()],
            can_run,
            leads_to: leads_to.map(str::to_owned),
        };
        assert_eq!(
            of("photo.png"),
            file("application/x-ms-dos-executable", true, Some("setup.exe"))
        );
        assert_eq!(of("note.bat"), file("text/plain", true, Some("note.txt")));
        assert_eq!(of("note.txt"), file("text/plain", false, None));
        assert_eq!(of("here"), Found::Folder);
        for not in ["gone.txt", "pipe", "none"] {
            assert!(matches!(of(not), Found::Not(_)), "{not}");
        }
    }
}
