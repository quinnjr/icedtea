//! How often the locker was started without an unlock in between.
//!
//! One that dies of a font, a picture or a compose table dies of it each time, perhaps only at the
//! first key. So the third in a row does without what is not needed for the password.

use std::path::PathBuf;

const FILE: &str = "icedtea-locker";
/// From this one on it is the plain version.
const PLAIN: u32 = 3;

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
        let before = || {
            let text = std::fs::read_to_string(file.as_ref()?).ok()?;
            text.trim().parse::<u32>().ok()
        };
        let before = if is_locked { before() } else { None };
        let count = before.unwrap_or(0).saturating_add(1);
        if let Some(file) = &file
            && let Err(err) = std::fs::write(file, count.to_string())
        {
            say!("cannot count the starts: {err}");
        }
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
}
