//! A try as the locker sees it: the `--ask` that it has started, and what it hears from it.

use std::io;
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd};
use std::process::Child;
use std::time::Duration;

use rustix::io::Errno;

use crate::child::{self, Variables, is_gone_within};
use crate::flow::{Asker, CannotAsk};
use crate::secret::Secret;
use crate::sys::Now;
use crate::wire::{self, Said};
use crate::{Setup, ask};

/// How long a try that was killed may take to be gone. One that takes longer is stuck in the
/// kernel, as on a disk that is gone.
const KILL_GRACE: Duration = Duration::from_millis(500);
/// The most of those before no more are started.
const MOST_STUCK: usize = 3;

/// Whether PAM can be started, or `None` if that is not known after `patience`.
pub fn check(setup: &Setup, patience: Duration) -> io::Result<Option<bool>> {
    let mut child = child::command(ask::ASK, ask::CHECK, &setup.variables()).spawn()?;
    let is_done = is_gone_within(&child, patience);
    if !is_done.unwrap_or(false) {
        let _ = child.kill();
        return Ok(None);
    }
    Ok(Some(child.wait()?.success()))
}

/// Whether another start may do better.
fn why_not(err: &io::Error) -> CannotAsk {
    let passes = [Errno::AGAIN, Errno::MFILE, Errno::NFILE, Errno::NOMEM];
    let is_one = |it: Errno| err.raw_os_error() == Some(it.raw_os_error());
    match passes.into_iter().any(is_one) {
        true => CannotAsk::Now,
        false => CannotAsk::Failed,
    }
}

/// Starts the tries, of which there is one at a time.
pub struct Attempts {
    variables: Variables,
    running: Option<(Child, OwnedFd)>,
    /// Those that were killed, and since when, by the clock that goes on.
    ending: Vec<(Child, Duration)>,
}

impl Attempts {
    pub fn new(setup: &Setup) -> Self {
        Self {
            variables: setup.variables(),
            running: None,
            ending: Vec::new(),
        }
    }

    /// Where the running one is heard.
    pub fn socket(&self) -> Option<BorrowedFd<'_>> {
        self.running.as_ref().map(|(_, socket)| socket.as_fd())
    }

    /// What it has said, if it has.
    pub fn hear(&self) -> Option<io::Result<Said>> {
        match Said::receive(self.socket()?) {
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => None,
            said => Some(said),
        }
    }

    fn reap(&mut self) {
        self.ending
            .retain_mut(|(child, _)| matches!(child.try_wait(), Ok(None)));
    }
}

impl Asker for Attempts {
    fn start(&mut self) -> Result<(), CannotAsk> {
        self.stop();
        self.reap();
        let now = Now::read().boot;
        let is_stuck = |(_, since): &&(Child, Duration)| now.saturating_sub(*since) > KILL_GRACE;
        if self.ending.iter().filter(is_stuck).count() >= MOST_STUCK {
            return Err(CannotAsk::Stuck);
        }
        match child::start(ask::ASK, &self.variables) {
            Ok(running) => {
                self.running = Some(running);
                Ok(())
            }
            Err(err) => {
                say!("cannot start --ask: {err}");
                Err(why_not(&err))
            }
        }
    }

    fn answer(&mut self, text: &Secret) -> bool {
        let sent = self
            .socket()
            .map(|socket| wire::answer(socket, text.expose()));
        sent.is_some_and(|sent| sent.is_ok())
    }

    fn stop(&mut self) {
        if let Some((mut child, _)) = self.running.take() {
            let _ = child.kill();
            self.ending.push((child, Now::read().boot));
        }
        self.reap();
    }

    /// It still has something to do, and ends by itself.
    fn let_go(&mut self) {
        self.running = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_passes_is_no_fault_of_the_program() {
        for (code, why) in [
            (libc::EAGAIN, CannotAsk::Now),
            (libc::EMFILE, CannotAsk::Now),
            (libc::ENFILE, CannotAsk::Now),
            (libc::ENOMEM, CannotAsk::Now),
            (libc::ENOENT, CannotAsk::Failed),
            (libc::EACCES, CannotAsk::Failed),
        ] {
            assert_eq!(why_not(&io::Error::from_raw_os_error(code)), why, "{code}");
        }
        assert_eq!(why_not(&io::Error::other("else")), CannotAsk::Failed);
    }
}
