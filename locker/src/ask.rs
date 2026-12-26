//! `--ask`: one try with PAM, in a process of its own that ends with its answer.

use std::cell::Cell;
use std::ffi::{CStr, OsString};
use std::os::fd::{BorrowedFd, OwnedFd, RawFd};

use rustix::process::{Pid, Signal};

use crate::pam::{self, Pam, Talk};
use crate::wire::{No, Packet, Said};
use crate::{Setup, service, sys};

pub const SERVICE: &CStr = c"icedtea-locker";
/// The argument that makes the program this one. The socket and the process that started it follow,
/// or [`CHECK`].
pub const ASK: &str = "--ask";
pub const CHECK: &str = "--check";

/// How long the rest may take, once the answer is a yes. This process ends then. A program that a
/// module has started, and that does not end with it, goes on, as it would after a login.
const AFTERWARDS: u32 = 2;

/// Whoever is asked, at the other end of the socket.
struct Locker {
    socket: OwnedFd,
    /// Whether PAM has asked for anything.
    was_asked: Cell<bool>,
}

impl Talk for &Locker {
    fn ask(&mut self, echo: bool, text: String, give: &mut dyn FnMut(&[u8])) -> Option<()> {
        self.was_asked.set(true);
        self.say(&Said::Prompt { echo, text })?;
        let mut packet = Packet::new();
        give(packet.answer(&self.socket).ok()?);
        Some(())
    }

    fn tell(&mut self, is_error: bool, text: String) -> Option<()> {
        self.say(&match is_error {
            true => Said::Error(text),
            false => Said::Info(text),
        })
    }
}

impl Locker {
    fn say(&self, said: &Said) -> Option<()> {
        said.send(&self.socket).ok()
    }
}

/// Be `--ask` with these arguments after it, and return the status to exit with.
pub fn run(setup: &Setup, arguments: &[OsString]) -> u8 {
    let mut numbers = arguments
        .iter()
        .map(|text| text.to_str()?.parse::<i32>().ok());
    let is_check = arguments.first().is_some_and(|first| first == CHECK);
    let socket = numbers.next().flatten().filter(|socket| *socket > 2);
    let parent = numbers.next_back().flatten().and_then(Pid::from_raw);
    // Nothing of what follows is shown to anyone, or left without whoever waits for it.
    sys::reset_signals();
    sys::close_inherited(socket);
    let is_ready = sys::keep_private().is_ok()
        && rustix::process::set_parent_process_death_signal(Some(Signal::KILL)).is_ok()
        && parent.is_some()
        && rustix::process::getppid() == parent;
    if !is_ready {
        say!("--ask is for the lock screen alone");
        return 2;
    }
    let _ = rustix::thread::set_name(c"icedtea-locker");
    if is_check {
        return check(setup);
    }
    let Some(socket) = socket.and_then(take_socket) else {
        say!("--ask without a socket");
        return 2;
    };
    let locker = Locker {
        socket,
        was_asked: Cell::new(false),
    };
    if locker.say(&Said::Ready).is_none() {
        return 1;
    }
    match ask(setup, &locker) {
        Ok(()) => 0,
        Err(no) => {
            let _ = locker.say(&Said::No(no));
            1
        }
    }
}

/// The socket that the locker has left open for us. The programs that a module starts do not get
/// it.
fn take_socket(socket: RawFd) -> Option<OwnedFd> {
    // SAFETY: it is not closed while it is borrowed. A number that is none makes the call fail.
    let given = unsafe { BorrowedFd::borrow_raw(socket) };
    rustix::io::fcntl_dupfd_cloexec(given, 3).ok().inspect(|_| {
        // SAFETY: nobody has it but this function, and `given` is not used any more.
        unsafe { rustix::io::close(socket) };
    })
}

/// Say it in the journal, if there is one. The programs that a module starts are to end by SIGPIPE,
/// but this process has to give its answer: this is for when PAM is done. The locker kills it once
/// it has that, so that nothing could be said afterwards.
fn note(what: std::fmt::Arguments<'_>) {
    sys::ignore_broken_pipes();
    say!("{what}");
}

fn ask(setup: &Setup, locker: &Locker) -> Result<(), No> {
    let mut pam = start(setup, locker).map_err(|()| No::Failed)?;
    match pam.authenticate() {
        pam::SUCCESS => {}
        status => {
            note(format_args!("PAM did not say yes ({status})"));
            // As without its file: PAM goes by `other` then, which says no to everyone.
            if !locker.was_asked.get()
                && let Err(err) =
                    service::check(&setup.pam_directories(), &SERVICE.to_string_lossy())
            {
                note(format_args!("{err}"));
            }
            return Err(match pam::is_refusal(status) {
                true => No::Wrong,
                false => No::Failed,
            });
        }
    }
    // The locker goes now, and whoever started it ends all that it leaves behind. The rest is
    // done without either, and without end by nobody.
    let _ = rustix::process::setpgid(None, None);
    let _ = rustix::process::set_parent_process_death_signal(None);
    sys::alarm(AFTERWARDS);
    if locker.say(&Said::Yes).is_none() {
        return Ok(());
    }
    // This session is open, whatever becomes of the account. But some modules count wrong tries
    // until they are asked this.
    let account = pam.account();
    let refreshed = pam.refresh();
    if (account, refreshed) != (pam::SUCCESS, pam::SUCCESS) {
        note(format_args!(
            "unlocked; PAM says {account} of the account and {refreshed} of its tickets"
        ));
    }
    Ok(())
}

/// Whether PAM has all that a try begins with.
fn check(setup: &Setup) -> u8 {
    struct Nobody;
    impl Talk for Nobody {
        fn ask(&mut self, _: bool, _: String, _: &mut dyn FnMut(&[u8])) -> Option<()> {
            None
        }
        fn tell(&mut self, _: bool, _: String) -> Option<()> {
            None
        }
    }
    let directories = setup.pam_directories();
    if let Err(err) = service::check(&directories, &SERVICE.to_string_lossy()) {
        say!("{err}");
        return 1;
    }
    u8::from(start(setup, Nobody).is_err())
}

fn start<T: Talk>(setup: &Setup, talk: T) -> Result<Pam<T>, ()> {
    let Some(user) = sys::user_name() else {
        note(format_args!("the user with this number has no name"));
        return Err(());
    };
    Pam::start(SERVICE, &user, setup.pam_directory.as_deref(), talk)
        .map_err(|status| note(format_args!("PAM cannot be started ({status})")))
}
