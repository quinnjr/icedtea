//! The pipes that the clipboard goes through. At the other end is another program, which may never
//! write, never read, or never come to an end.

use std::io::{Read as _, Write as _};
use std::os::fd::{AsFd as _, OwnedFd};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use zeroize::Zeroizing;

/// How long whoever asked for the clipboard has got to read it.
///
/// That fd is a pipe the *peer* created and controls the read end of; a
/// malicious or stalled peer can shrink it and never drain it. This bounds
/// how long we keep trying before giving up on that one transfer.
const SEND_DEADLINE: Duration = Duration::from_secs(5);

/// How many programs can be written to at once.
const MOST_WRITERS: usize = 4;

/// How long a program that ends waits for those that read what it had on the clipboard.
const LAST: Duration = Duration::from_millis(300);

/// Those that are being written to, and what is told when there are none any more.
struct Writers(Mutex<usize>, Condvar);

/// One of them, until it is through.
struct Writer(&'static Writers);

impl Drop for Writer {
    fn drop(&mut self) {
        let mut count = self.0.count();
        *count -= 1;
        if *count == 0 {
            self.0.1.notify_all();
        }
    }
}

static WRITERS: Writers = Writers::new();

impl Writers {
    const fn new() -> Self {
        Self(Mutex::new(0), Condvar::new())
    }

    fn count(&self) -> MutexGuard<'_, usize> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn send(&'static self, fd: OwnedFd, payload: &[u8]) {
        let mut count = self.count();
        if *count >= MOST_WRITERS {
            tracing::warn!("too many programs ask for the clipboard and do not read it");
            return;
        }
        *count += 1;
        drop(count);
        let writer = Writer(self);
        let payload = Zeroizing::new(payload.to_vec());
        let run = move || {
            let _writer = writer;
            write(fd, &payload, SEND_DEADLINE);
        };
        let thread = std::thread::Builder::new().name("clipboard".to_string());
        if let Err(err) = thread.spawn(run) {
            tracing::warn!(%err, "could not start a thread for the clipboard");
        }
    }

    /// Whether all of them were through within that time.
    fn finish(&self, within: Duration) -> bool {
        let wait = |count: &mut usize| *count > 0;
        let end = self.1.wait_timeout_while(self.count(), within, wait);
        !end.unwrap_or_else(PoisonError::into_inner).1.timed_out()
    }
}

/// Write `payload` to a `Send` event's pipe fd, without waiting for whoever reads it.
///
/// It goes to a thread of its own, of which there are only so many: who asks while each of them
/// waits for another program gets nothing.
pub fn send(fd: OwnedFd, payload: &[u8]) {
    WRITERS.send(fd, payload);
}

/// Wait a moment until what was sent is read. The threads end with the program, and whoever reads
/// would take the part that it has got for all.
pub fn finish() {
    if !WRITERS.finish(LAST) {
        tracing::warn!("a program did not get all of the clipboard");
    }
}

/// Write `payload` to a `Send` event's pipe fd, with a deadline.
///
/// Mirrors [`read`]'s shape but for the write side: the fd is
/// switched to non-blocking and polled for `POLLOUT` so a peer that shrinks
/// its pipe and never reads cannot hang the caller forever.
fn write(fd: OwnedFd, payload: &[u8], deadline: Duration) {
    use rustix::event::{PollFlags, Timespec};
    use rustix::fs::OFlags;

    if let Err(err) = rustix::fs::fcntl_setfl(&fd, OFlags::NONBLOCK) {
        tracing::warn!(%err, "could not set O_NONBLOCK on a selection send pipe; not sending");
        return;
    }
    let until = Instant::now() + deadline;
    let mut file = std::fs::File::from(fd);
    let mut written = 0usize;
    while written < payload.len() {
        let now = Instant::now();
        if now >= until {
            tracing::warn!("a selection send did not finish within its deadline; abandoning it");
            return;
        }
        let remaining = until - now;
        let borrowed = file.as_fd();
        let mut fds = [rustix::event::PollFd::new(&borrowed, PollFlags::OUT)];
        let timespec = Timespec {
            tv_sec: remaining.as_secs().min(i64::MAX as u64) as i64,
            tv_nsec: i64::from(remaining.subsec_nanos()),
        };
        match rustix::event::poll(&mut fds, Some(&timespec)) {
            Ok(0) => {
                tracing::warn!("a selection send timed out waiting for POLLOUT; abandoning it");
                return;
            }
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => continue,
            Err(err) => {
                tracing::warn!(%err, "poll failed on a selection send pipe; abandoning it");
                return;
            }
        }
        match file.write(&payload[written..]) {
            Ok(0) => {
                tracing::warn!("a selection send pipe accepted 0 bytes; abandoning it");
                return;
            }
            Ok(n) => written += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(err) => {
                tracing::warn!(%err, "write failed on a selection send pipe; abandoning it");
                return;
            }
        }
    }
}

/// Read a data offer's pipe to EOF, with a deadline.
///
/// `None` if it does not come to its end by then, or has more than `most` bytes: a part of a
/// password is worse than none. As it may be one, what was read is wiped.
///
/// Non-blocking reads plus `poll(2)`, not `read_to_end`: the other end is
/// another process and may never write, never close, or never stop.
#[must_use]
pub fn read(fd: OwnedFd, deadline: Duration, most: usize) -> Option<Zeroizing<Vec<u8>>> {
    use rustix::event::{PollFlags, Timespec};

    let until = Instant::now() + deadline;
    let mut file = std::fs::File::from(fd);
    let mut out = Zeroizing::new(Vec::new());
    let mut chunk = Zeroizing::new([0u8; 8192]);
    loop {
        let now = Instant::now();
        if now >= until {
            tracing::warn!("a selection offer did not finish within its deadline");
            return None;
        }
        let remaining = until - now;
        let borrowed = file.as_fd();
        let mut fds = [rustix::event::PollFd::new(&borrowed, PollFlags::IN)];
        let timespec = Timespec {
            tv_sec: remaining.as_secs().min(i64::MAX as u64) as i64,
            tv_nsec: i64::from(remaining.subsec_nanos()),
        };
        match rustix::event::poll(&mut fds, Some(&timespec)) {
            Ok(0) => continue,
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => return None,
        }
        match file.read(&mut chunk[..]) {
            Ok(0) => break,
            Ok(n) => {
                if out.len() + n > most {
                    tracing::warn!(most, "a selection is too long");
                    return None;
                }
                append(&mut out, &chunk[..n]);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    Some(out)
}

/// Put `more` at the end of `out`, which leaves no copy behind where it was.
fn append(out: &mut Zeroizing<Vec<u8>>, more: &[u8]) {
    let needs = out.len() + more.len();
    if out.capacity() < needs {
        let mut larger = Zeroizing::new(Vec::with_capacity(needs * 2));
        larger.extend_from_slice(out);
        *out = larger;
    }
    out.extend_from_slice(more);
}

#[cfg(test)]
mod tests {
    use super::{MOST_WRITERS, Writers};
    use std::io::Write as _;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    const MOST: usize = 16 * 1024 * 1024;

    #[test]
    fn a_writer_that_never_finishes_times_out_instead_of_hanging() {
        // The other end of a data offer is another client. It can be stopped
        // in a debugger, or malicious; a blocking read would hang the UI
        // thread forever.
        let (read, mut write) = std::io::pipe().expect("pipe");
        write.write_all(b"half a pass").expect("write");
        let started = std::time::Instant::now();
        let text = super::read(read.into(), Duration::from_millis(120), MOST);
        assert!(text.is_none());
        assert!(started.elapsed() < Duration::from_secs(2), "it hung");
        drop(write);
    }

    #[test]
    fn a_send_to_a_peer_that_never_drains_times_out_instead_of_hanging() {
        // The read end of a `Send` pipe belongs to the requesting peer. A
        // malicious or stalled peer can shrink the pipe and never read it;
        // a blocking write would hang the UI thread forever.
        let (read, write) = std::io::pipe().expect("pipe");
        // Bigger than any reasonable pipe buffer, so the write can't just
        // complete into kernel buffering before the deadline is checked.
        let payload = vec![b'x'; 8 * 1024 * 1024];
        let started = std::time::Instant::now();
        super::write(write.into(), &payload, Duration::from_millis(150));
        assert!(started.elapsed() < Duration::from_secs(2), "it hung");
        drop(read);
    }

    #[test]
    fn a_send_that_fits_the_pipe_buffer_completes() {
        let (mut read, write) = std::io::pipe().expect("pipe");
        let handle = std::thread::spawn(move || {
            let mut buf = Vec::new();
            std::io::Read::read_to_end(&mut read, &mut buf).expect("read");
            buf
        });
        super::write(
            write.into(),
            "hello wörld".as_bytes(),
            Duration::from_secs(2),
        );
        let received = handle.join().expect("reader thread");
        assert_eq!(received, "hello wörld".as_bytes());
    }

    /// Nothing is made of what is too long, however long it goes on; and all of what is not.
    // Mutation checks: cut it off; count what is in it without the last that came.
    #[test]
    fn what_is_too_long_is_not_read() {
        for most in [64 * 1024, MOST] {
            let (read, mut write) = std::io::pipe().expect("pipe");
            let writer =
                std::thread::spawn(move || while write.write_all(&[b'x'; 65536]).is_ok() {});
            let within = Duration::from_secs(20);
            assert!(super::read(read.into(), within, most).is_none());
            writer.join().expect("it is told that nobody reads");
        }
        let text = b"world ".repeat(200_000);
        for (most, is_read) in [(text.len(), true), (text.len() - 1, false)] {
            let (read, mut write) = std::io::pipe().expect("pipe");
            let bytes = text.clone();
            std::thread::spawn(move || write.write_all(&bytes));
            let read = super::read(read.into(), Duration::from_secs(20), most);
            assert_eq!(read.as_deref(), is_read.then_some(&text));
        }
    }

    /// Whoever asks for the clipboard and does not read it holds up neither us nor, at some
    /// point, a thread more.
    // Mutation checks: write it here; have as many threads as there are who ask.
    #[test]
    fn a_program_that_does_not_read_is_not_waited_for() {
        static WRITERS: Writers = Writers::new();
        let payload = vec![b'x'; 1024 * 1024];
        let started = std::time::Instant::now();
        let mut pipes: Vec<_> = (0..MOST_WRITERS + 1)
            .map(|_| {
                let (read, write) = std::io::pipe().expect("pipe");
                WRITERS.send(write.into(), &payload);
                read
            })
            .collect();
        assert!(started.elapsed() < Duration::from_secs(1), "it waited");
        let read = |pipe: &mut std::io::PipeReader| {
            let mut all = Vec::new();
            std::io::Read::read_to_end(pipe, &mut all).expect("read");
            all.len()
        };
        assert_eq!(read(&mut pipes[MOST_WRITERS]), 0);
        assert_eq!(read(&mut pipes[0]), payload.len());
    }

    /// Who still reads has got all by the end, and who does not is waited for only so long.
    // Mutation checks: do not wait; wait without a limit; say nothing when one is through.
    #[test]
    fn what_is_sent_is_read_before_the_end() {
        static WRITERS: Writers = Writers::new();
        let payload = vec![b'x'; 1024 * 1024];
        assert!(WRITERS.finish(Duration::ZERO), "there is none");
        let (mut from, write) = std::io::pipe().expect("pipe");
        WRITERS.send(write.into(), &payload);
        let has = Arc::<AtomicUsize>::default();
        let count = Arc::clone(&has);
        let reader = std::thread::spawn(move || {
            let mut chunk = [0; 32 * 1024];
            loop {
                std::thread::sleep(Duration::from_millis(3));
                match std::io::Read::read(&mut from, &mut chunk).expect("read") {
                    0 => return,
                    n => count.fetch_add(n, Ordering::SeqCst),
                };
            }
        });
        let begun = std::time::Instant::now();
        assert!(WRITERS.finish(Duration::from_secs(20)));
        assert!(begun.elapsed() < Duration::from_secs(15), "nobody said so");
        // What is left is in the pipe, which outlives us.
        let has_by_then = has.load(Ordering::SeqCst);
        assert!(has_by_then >= payload.len() - 128 * 1024, "{has_by_then}");
        reader.join().expect("the reader");
        assert_eq!(has.load(Ordering::SeqCst), payload.len());

        let (unread, write) = std::io::pipe().expect("pipe");
        WRITERS.send(write.into(), &payload);
        let begun = std::time::Instant::now();
        assert!(!WRITERS.finish(Duration::from_millis(100)));
        let took = begun.elapsed();
        assert!(took >= Duration::from_millis(100) && took < Duration::from_secs(3));
        drop(unread);
    }
}
