//! Memory that is freed goes back to the system.
//!
//! A window that closes leaves tens of MiB free, in pieces between what is still in use, and
//! the C library keeps those: for each thread that has allocated, in an arena of its own.

use std::sync::OnceLock;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

/// How many arenas all threads share. The start menu opened ten times in a row leaves 61 MiB
/// with one, 105 with two and 190 with four, and opens as fast with one: hardly ever do two
/// threads allocate at a time.
const ARENAS: i32 = 1;

/// For how long nothing has closed when it is time to look.
const QUIET: Duration = Duration::from_secs(2);

/// The one that [`keep_small`] has started.
static CLOSED: OnceLock<Sender<()>> = OnceLock::new();

/// Have this process keep little memory that it does not use. This goes to the start of `main`,
/// before there is another thread. It is not by the environment, which the programs that this
/// one starts would inherit. Returns what of that could not be done, as nothing is logged yet.
#[must_use]
pub fn keep_small() -> Vec<String> {
    #[cfg_attr(not(target_env = "gnu"), expect(unused_mut))]
    let mut failed = Vec::new();
    #[cfg(target_env = "gnu")]
    {
        // SAFETY: it takes two numbers, and sets a limit.
        let is_set = unsafe { libc::mallopt(libc::M_ARENA_MAX, ARENAS) } == 1;
        if !is_set {
            failed.push("the C library takes no limit for its arenas".to_string());
        }
        let (closed, news) = channel();
        // That takes some 5 ms for 40 MiB, less than a frame, in which nobody else allocates.
        let trim = || {
            // SAFETY: it only gives back what is free.
            unsafe { libc::malloc_trim(0) };
        };
        let spawned = std::thread::Builder::new()
            .name("heap".into())
            .spawn(move || trim_when_quiet(&news, QUIET, trim));
        match spawned {
            Ok(_) => {
                let _ = CLOSED.set(closed);
            }
            Err(err) => failed.push(format!("no thread to give memory back: {err}")),
        }
    }
    failed
}

/// Something that takes much memory has closed. Once nothing else has for a while, what it has
/// left is given back.
pub fn closed() {
    if let Some(closed) = CLOSED.get() {
        let _ = closed.send(());
    }
}

/// From how many bytes on a piece of memory is one of its own, which goes back to the system once
/// it is freed.
#[cfg(target_env = "gnu")]
const LARGE: libc::c_int = 1 << 20;

/// Have this process give a large piece of memory back as soon as it is freed. The C library does
/// so at first, but keeps those as large as any that was freed before: after ten changes of the
/// wallpaper the compositor had 40 MiB of its own instead of 19 at 1920x1080, and 82 instead of
/// 66 at 3840x2160, with the same frame times. The settings kept 42 MiB of the wallpapers they
/// had made small pictures of. This goes to the start of `main`, as
/// [`keep_small`] does. Returns whether it could be done.
#[must_use]
pub fn give_large_back() -> bool {
    #[cfg(target_env = "gnu")]
    {
        // SAFETY: it takes two numbers, and sets a limit.
        unsafe { libc::mallopt(libc::M_MMAP_THRESHOLD, LARGE) == 1 }
    }
    #[cfg(not(target_env = "gnu"))]
    true
}

/// `trim` once after each burst of `closed`, until there is nobody to tell.
fn trim_when_quiet(closed: &Receiver<()>, quiet: Duration, trim: impl Fn()) {
    while closed.recv().is_ok() {
        while closed.recv_timeout(quiet).is_ok() {}
        trim();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A large piece is one of its own even after another was freed.
    // Mutation check: set no limit.
    #[cfg(target_env = "gnu")]
    #[test]
    fn a_large_piece_does_not_stay() {
        // SAFETY: it only counts.
        let large = || unsafe { libc::mallinfo2() }.hblkhd;
        assert!(give_large_back());
        for _ in 0..3 {
            let before = large();
            let piece = std::hint::black_box(vec![1_u8; 8 << 20]);
            assert!(large() >= before + piece.len());
            drop(piece);
            assert_eq!(large(), before);
        }
    }

    // Mutation checks: trim for each one; trim without a pause.
    #[test]
    fn a_burst_is_followed_by_one_trim_once_it_is_over() {
        let quiet = Duration::from_millis(200);
        let (closed, news) = channel();
        let (trimmed, trims) = channel();
        let thread = std::thread::spawn(move || {
            trim_when_quiet(&news, quiet, move || trimmed.send(()).expect("wanted"));
        });
        for _ in 0..2 {
            for _ in 0..5 {
                closed.send(()).expect("heard");
                assert!(trims.recv_timeout(quiet / 20).is_err(), "not yet");
            }
            let patience = Duration::from_secs(30);
            trims.recv_timeout(patience).expect("a trim");
            assert!(trims.recv_timeout(quiet * 2).is_err(), "once");
        }
        drop(closed);
        thread.join().expect("it ends");
    }
}
