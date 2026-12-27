//! What is typed, in the one place where it is.

use std::ptr::NonNull;

use rustix::mm::{Advice, MapFlags, ProtFlags};
use zeroize::Zeroize as _;

/// The most bytes of a password, which is libpam's own limit (`PAM_MAX_RESP_SIZE`).
pub const MOST: usize = 512;

/// A password on a page of its own that is never copied, grown, swapped or dumped.
///
/// It has neither `Debug` nor `Clone` nor a way to its text but [`Self::expose`], for whoever
/// hands it to PAM.
pub struct Secret {
    page: NonNull<[u8; MOST]>,
    mapped: usize,
    len: usize,
}

impl Secret {
    pub fn new() -> std::io::Result<Self> {
        let mapped = rustix::param::page_size().max(MOST);
        // SAFETY: a new mapping, of nothing that anyone else has.
        let page = unsafe {
            rustix::mm::mmap_anonymous(
                std::ptr::null_mut(),
                mapped,
                ProtFlags::READ | ProtFlags::WRITE,
                MapFlags::PRIVATE,
            )
        }?;
        // One that fails, as the first does at a limit of the user's, is no reason to leave out the
        // others.
        // SAFETY: the page that was just mapped. A child of ours finds zeros there.
        let kept = unsafe {
            [
                ("the swap", rustix::mm::mlock(page, mapped)),
                (
                    "a dump",
                    rustix::mm::madvise(page, mapped, Advice::LinuxDontDump),
                ),
                (
                    "a child",
                    rustix::mm::madvise(page, mapped, Advice::LinuxWipeOnFork),
                ),
            ]
        };
        for (place, kept) in kept {
            if let Err(err) = kept {
                say!("cannot keep the password out of {place}: {err}");
            }
        }
        let page = NonNull::new(page.cast()).ok_or(std::io::ErrorKind::OutOfMemory)?;
        Ok(Self {
            page,
            mapped,
            len: 0,
        })
    }

    fn bytes(&self) -> &[u8; MOST] {
        // SAFETY: it is mapped as long as `self` is, zeroed at first, and ours alone.
        unsafe { self.page.as_ref() }
    }

    fn bytes_mut(&mut self) -> &mut [u8; MOST] {
        // SAFETY: as above.
        unsafe { self.page.as_mut() }
    }

    /// Add `text`, or nothing of it if there is no room for all.
    pub fn push(&mut self, text: &str) -> bool {
        let start = self.len;
        let Some(room) = self.bytes_mut().get_mut(start..start + text.len()) else {
            return false;
        };
        room.copy_from_slice(text.as_bytes());
        self.len += text.len();
        true
    }

    /// Take the last character away.
    pub fn pop(&mut self) {
        while self.len > 0 {
            self.len -= 1;
            let at = self.len;
            let byte = std::mem::take(&mut self.bytes_mut()[at]);
            // Not one in the middle of a character.
            if byte & 0b1100_0000 != 0b1000_0000 {
                return;
            }
        }
    }

    pub fn clear(&mut self) {
        self.bytes_mut().zeroize();
        self.len = 0;
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// How many characters it has.
    pub fn count(&self) -> usize {
        let is_start = |byte: &&u8| **byte & 0b1100_0000 != 0b1000_0000;
        self.expose().iter().filter(is_start).count()
    }

    pub fn expose(&self) -> &[u8] {
        &self.bytes()[..self.len]
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.clear();
        // SAFETY: mapped by `new`, and nothing refers to it any more.
        let _ = unsafe { rustix::mm::munmap(self.page.as_ptr().cast(), self.mapped) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn characters_come_and_go_whole() {
        let mut typed = Secret::new().expect("a page");
        for text in ["a", "ß", "€", "𝄞", "e\u{301}"] {
            assert!(typed.push(text));
        }
        assert_eq!(typed.count(), 6);
        for left in ["aß€𝄞e", "aß€𝄞", "aß€", "aß", "a", "", ""] {
            typed.pop();
            assert!(typed.expose() == left.as_bytes(), "{}", left.len());
        }
        assert!(typed.bytes().iter().all(|byte| *byte == 0));
    }

    #[test]
    fn it_is_full_at_512_bytes_and_takes_no_part_of_a_character() {
        let mut typed = Secret::new().expect("a page");
        for _ in 0..MOST - 1 {
            assert!(typed.push("x"));
        }
        assert!(!typed.push("ß"));
        assert_eq!(typed.count(), MOST - 1);
        assert!(typed.push("x"));
        assert!(!typed.push("x"));
        typed.clear();
        assert!(typed.is_empty());
        assert!(typed.bytes().iter().all(|byte| *byte == 0));
    }

    /// What is said of its page in the process's own list.
    // Mutation checks: leave out each of the three.
    #[test]
    fn its_page_is_locked_and_not_dumped_or_inherited() {
        let typed = Secret::new().expect("a page");
        let maps = std::fs::read_to_string("/proc/self/smaps").expect("smaps");
        let page = typed.page.as_ptr().addr();
        // Two that are next to each other, as that of another test, are one to the kernel.
        let has_page = |line: &str| {
            let range = line.split_whitespace().next()?.split_once('-')?;
            let [start, end] = [range.0, range.1].map(|it| usize::from_str_radix(it, 16));
            Some((start.ok()?..end.ok()?).contains(&page))
        };
        let mut lines = maps.lines().skip_while(|line| has_page(line) != Some(true));
        let flags = lines.find_map(|line| line.strip_prefix("VmFlags:"));
        let flags: Vec<_> = flags.expect("its flags").split_whitespace().collect();
        for flag in ["lo", "dd", "wf"] {
            assert!(flags.contains(&flag), "{flag}: {flags:?}");
        }
    }
}
