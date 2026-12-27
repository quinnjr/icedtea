//! The files that a test reads along with the program that writes them, `$ICEDTEA_PROBE_REPORT`
//! and those beside it. Nothing is written without a test that asks for it.
//!
//! A write is not seen all at once: a reader in between gets the first pages of it, or an empty
//! file where that is written anew.

use std::fs::{File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::Path;

/// Add `text` to the end of the file. [`read`] has all of it or nothing.
///
/// # Errors
///
/// If it cannot be written.
pub fn append(path: &Path, text: &str) -> std::io::Result<()> {
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    // Where there are no locks it is written all the same.
    let _ = file.lock();
    file.write_all(text.as_bytes())
}

/// Have `text` alone in the file. Any reader has all of the old or all of the new.
///
/// # Errors
///
/// If it cannot be written.
pub fn replace(path: &Path, text: &str) -> std::io::Result<()> {
    let mut new = path.as_os_str().to_owned();
    new.push(".new");
    std::fs::write(&new, text)?;
    std::fs::rename(&new, path)
}

/// What is in the file, with nothing that is only half there.
///
/// # Errors
///
/// If it cannot be read.
pub fn read(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let _ = file.lock_shared();
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read as fast as it goes while `write` writes some pages 3000 times, and give each to
    /// `check`.
    fn read_along(write: fn(&Path, &str) -> std::io::Result<()>, check: impl Fn(&str)) {
        let dir = tempfile::tempdir().expect("a directory");
        let path = dir.path().join("report");
        let text = format!("frame\n{}end\n", "alloc a 1 2 3 4\n".repeat(700));
        write(&path, &text).expect("written");
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                for turn in 0..3000 {
                    // Or it gets long.
                    if turn % 20 == 0 {
                        replace(&path, &text).expect("written");
                    }
                    write(&path, &text).expect("written");
                }
            });
            while !writer.is_finished() {
                check(&read(&path).expect("read"));
            }
        });
    }

    // Mutation check: take no lock in `append`, or none in `read`.
    #[test]
    fn a_reader_has_no_half_of_what_is_added() {
        read_along(append, |text| {
            let (frames, ends) = (text.matches("frame\n"), text.matches("end\n"));
            assert_eq!(frames.count(), ends.count());
            assert!(text.ends_with("end\n"));
        });
    }

    // Mutation check: write to the file itself in `replace`.
    #[test]
    fn a_reader_finds_no_file_that_is_yet_to_be_written_again() {
        read_along(replace, |text| {
            assert!(text.starts_with("frame\n") && text.ends_with("end\n"));
            assert_eq!(text.matches("frame\n").count(), 1);
        });
    }
}
