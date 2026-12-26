//! How often the locker was started without an unlock in between.
//!
//! One that dies of a font, a picture or a compose table dies of it each time, perhaps only at the
//! first key. So the third in a row does without what is not needed for the password.

use std::fs::File;
use std::io::{self, Read as _};
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};

use rustix::fs::{Mode, OFlags};

const FILE: &str = "icedtea-locker";
/// From this one on it is the plain version.
const PLAIN: u32 = 3;
/// The most bytes of the file that are read.
const LONGEST: u64 = 16;

pub struct Starts {
    file: Option<PathBuf>,
    count: u32,
}

impl Starts {
    /// Count this one. Whoever locks an open session is the first. A file that cannot be read or
    /// written is none, and no reason not to lock.
    pub fn count(is_locked: bool) -> Self {
        let directory = std::env::var_os("XDG_RUNTIME_DIR").filter(|path| !path.is_empty());
        Self::count_in(directory.map(PathBuf::from), is_locked)
    }

    fn count_in(directory: Option<PathBuf>, is_locked: bool) -> Self {
        let file = directory.map(|directory| directory.join(FILE));
        let count = file.as_ref().map(|file| add_one(file, is_locked));
        let count = count.unwrap_or(Ok(1)).unwrap_or_else(|err| {
            say!("cannot count the starts: {err}");
            1
        });
        Self { file, count }
    }

    pub fn is_plain(&self) -> bool {
        self.count >= PLAIN
    }

    /// It has worked.
    pub fn forget(&self) {
        if let Some(file) = &self.file {
            let _ = std::fs::remove_file(file);
        }
    }
}

/// The count with this start, which is in the file then. Whatever is there in its place, this does
/// not wait for it, follow it or read all of it.
fn add_one(file: &Path, is_locked: bool) -> io::Result<u32> {
    let flags = OFlags::RDWR | OFlags::CREATE;
    let flags = flags | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = File::from(rustix::fs::open(file, flags, Mode::RUSR | Mode::WUSR)?);
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("the count is no file"));
    }
    let mut text = String::new();
    // One that is not text is none.
    let _ = (&file).take(LONGEST).read_to_string(&mut text);
    let before = text.trim().parse::<u32>().ok().filter(|_| is_locked);
    let count = before.unwrap_or(0).saturating_add(1);
    file.set_len(0)?;
    file.write_all_at(count.to_string().as_bytes(), 0)?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Mutation checks: count an open session's, do not write, forget nothing.
    #[test]
    fn the_third_start_in_a_row_is_plain() {
        let directory = tempfile::tempdir().expect("a directory");
        let start = |is_locked| Starts::count_in(Some(directory.path().to_owned()), is_locked);
        for is_plain in [false, false, true, true] {
            assert_eq!(start(true).is_plain(), is_plain);
        }
        assert!(!start(false).is_plain(), "it was open");
        assert!(!start(true).is_plain());
        assert!(start(true).is_plain());
        start(true).forget();
        assert!(!start(true).is_plain());
    }

    #[test]
    fn a_count_that_is_none_does_no_harm() {
        let directory = tempfile::tempdir().expect("a directory");
        let path = directory.path().join(FILE);
        let start = || Starts::count_in(Some(directory.path().to_owned()), true);
        for text in ["", "-1", "99999999999999999999", "x", "\0"] {
            std::fs::write(&path, text).expect("write");
            assert!(!start().is_plain(), "{text:?}");
        }
        std::fs::write(&path, u32::MAX.to_string()).expect("write");
        assert!(start().is_plain());
        std::fs::remove_file(&path).expect("remove");
        std::fs::create_dir(&path).expect("a directory in its place");
        start().forget();
        assert!(!start().is_plain());
        assert!(!Starts::count_in(None, true).is_plain());
    }

    // Mutation checks: leave out NOFOLLOW or NONBLOCK, or let others read it.
    #[test]
    fn a_count_is_a_file_of_the_users_own() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = tempfile::tempdir().expect("a directory");
        let path = directory.path().join(FILE);
        let start = || Starts::count_in(Some(directory.path().to_owned()), true);
        start();
        let mode = std::fs::metadata(&path).expect("it").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        // Something else's file is not written over.
        let other = directory.path().join("other");
        std::fs::write(&other, "7").expect("write");
        std::fs::remove_file(&path).expect("remove");
        std::os::unix::fs::symlink(&other, &path).expect("a link");
        assert!(!start().is_plain());
        assert_eq!(std::fs::read_to_string(&other).expect("read"), "7");
        // Nobody writes to this one, and whoever reads from it waits.
        std::fs::remove_file(&path).expect("remove");
        let made = std::process::Command::new("mkfifo").arg(&path).status();
        assert!(made.expect("mkfifo").success());
        assert!(!start().is_plain());
        assert!(!start().is_plain());
        assert!(!start().is_plain());
    }
}
