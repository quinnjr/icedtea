//! A process that the locker starts: this very program again, with an argument that says as what.

use std::ffi::OsString;
use std::io;
use std::os::fd::{AsRawFd as _, BorrowedFd, OwnedFd, RawFd};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::FdFlags;
use rustix::net::{AddressFamily, SocketFlags, SocketType};
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open};

use crate::sys;

pub type Variables = Vec<(OsString, OsString)>;

pub fn socket_pair() -> io::Result<(OwnedFd, OwnedFd)> {
    let flags = SocketFlags::CLOEXEC;
    let pair = rustix::net::socketpair(AddressFamily::UNIX, SocketType::SEQPACKET, flags, None);
    Ok(pair?)
}

/// This very program, whatever became of its file since it was started. `what` takes the place of
/// a socket if it needs none.
pub fn command(role: &str, what: &str, variables: &Variables) -> Command {
    let mut command = Command::new("/proc/self/exe");
    command
        .args([role, what, &std::process::id().to_string()])
        .env_clear()
        .envs(variables.iter().map(|(name, value)| (name, value)))
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    command
}

/// Start it, with a socket between it and this process.
pub fn start(role: &str, variables: &Variables) -> io::Result<(Child, OwnedFd)> {
    let (here, there) = socket_pair()?;
    // For the child, which no other is started next to.
    rustix::io::fcntl_setfd(&there, FdFlags::empty())?;
    let child = command(role, &there.as_raw_fd().to_string(), variables).spawn()?;
    Ok((child, here))
}

pub fn is_gone_within(child: &Child, patience: Duration) -> io::Result<bool> {
    let pid = i32::try_from(child.id()).ok().and_then(Pid::from_raw);
    let gone = pidfd_open(pid.ok_or(io::ErrorKind::NotFound)?, PidfdFlags::empty())?;
    let patience = Timespec::try_from(patience).map_err(io::Error::other)?;
    let mut gone = [PollFd::new(&gone, PollFlags::IN)];
    Ok(poll(&mut gone, Some(&patience))? > 0)
}

/// What a child was started with.
pub struct Given {
    socket: Option<RawFd>,
}

/// Be such a child, with what follows the role in its arguments. It does nothing that is shown to
/// anyone, or left without whoever waits for it. `None` if it was not the locker that started it.
pub fn be(arguments: &[OsString]) -> Option<Given> {
    let mut numbers = arguments
        .iter()
        .map(|text| text.to_str()?.parse::<i32>().ok());
    let socket = numbers.next().flatten().filter(|socket| *socket > 2);
    let parent = numbers.next_back().flatten().and_then(Pid::from_raw);
    sys::reset_signals();
    sys::close_inherited(socket);
    let is_ready = sys::keep_private().is_ok()
        && rustix::process::set_parent_process_death_signal(Some(Signal::KILL)).is_ok()
        && parent.is_some()
        && rustix::process::getppid() == parent;
    if !is_ready {
        return None;
    }
    let _ = rustix::thread::set_name(c"icedtea-locker");
    Some(Given { socket })
}

impl Given {
    /// The socket that the locker has left open for us. The programs that are started from here do
    /// not get it.
    pub fn socket(self) -> Option<OwnedFd> {
        let socket = self.socket?;
        // SAFETY: it is not closed while it is borrowed. A number that is none makes the call fail.
        let given = unsafe { BorrowedFd::borrow_raw(socket) };
        rustix::io::fcntl_dupfd_cloexec(given, 3).ok().inspect(|_| {
            // SAFETY: nobody has it but this function, and `given` is not used any more.
            unsafe { rustix::io::close(socket) };
        })
    }
}
