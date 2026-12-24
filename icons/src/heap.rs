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
