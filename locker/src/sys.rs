//! What the system is asked for that rustix has no call for, or no safe one.

use std::ffi::{CStr, CString, OsString};
use std::time::Duration;

use rustix::process::{DumpableBehavior, Resource, Rlimit};
use rustix::time::ClockId;

/// The two clocks that tell whether the machine slept: only one goes on then.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Now {
    pub awake: Duration,
    /// This one goes on. Whatever is to be over after some time is so by this one.
    pub boot: Duration,
}

impl Now {
    pub fn read() -> Self {
        let read = |clock| {
            let time = rustix::time::clock_gettime(clock);
            Duration::new(
                time.tv_sec.unsigned_abs(),
                u32::try_from(time.tv_nsec).unwrap_or(0),
            )
        };
        let mut now = Self {
            awake: read(ClockId::Monotonic),
            boot: read(ClockId::Boottime),
        };
        // Someone else may have had the processor in between, which is no sleep.
        for _ in 0..5 {
            let awake = read(ClockId::Monotonic);
            if awake.saturating_sub(now.awake) < Duration::from_millis(10) {
                break;
            }
            now = Self {
                awake,
                boot: read(ClockId::Boottime),
            };
        }
        now
    }

    /// How long the machine has slept since it was started.
    pub fn slept(self) -> Duration {
        self.boot.saturating_sub(self.awake)
    }
}

/// No memory of this process on the disk or in the hands of another of the user's.
pub fn keep_private() -> std::io::Result<()> {
    rustix::process::set_dumpable_behavior(DumpableBehavior::NotDumpable)?;
    let none = Rlimit {
        current: Some(0),
        maximum: Some(0),
    };
    rustix::process::setrlimit(Resource::Core, none)?;
    Ok(())
}

/// A panic ends the process at once, and says where it was and not what about.
pub fn abort_on_panic() {
    std::panic::set_hook(Box::new(|info| {
        let place = info.location().map(ToString::to_string);
        say!("panicked at {}", place.as_deref().unwrap_or("?"));
        std::process::abort();
    }));
}

/// Whoever started this process may have blocked or ignored any signal, and both are inherited.
/// Rust itself ignores SIGPIPE, which the programs that a module of PAM starts are not to inherit.
pub fn reset_signals() {
    // SAFETY: no handler of anyone is taken away, as this is the start of the process.
    unsafe {
        for signal in 1..=libc::SIGRTMAX() {
            libc::signal(signal, libc::SIG_DFL);
        }
        let mut none: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&raw mut none);
        libc::sigprocmask(libc::SIG_SETMASK, &raw const none, std::ptr::null_mut());
    }
}

/// A journal that is gone, or a compositor, makes a write fail and does not end this process.
pub fn ignore_broken_pipes() {
    // SAFETY: as above.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

/// End this process with `SIGALRM` in so many seconds, or, for 0, do not.
pub fn alarm(seconds: u32) {
    // SAFETY: it has no conditions.
    unsafe {
        libc::alarm(seconds);
    }
}

/// Close what this process was given, but for the standard three and `kept`.
pub fn close_inherited(kept: Option<i32>) {
    let close = |from: u32, to: u32| {
        if from <= to {
            // SAFETY: this is the start of the process, which has opened nothing yet that is still
            // open, but for `kept`.
            let closed = unsafe { libc::syscall(libc::SYS_close_range, from, to, 0) };
            if closed != 0 {
                let err = std::io::Error::last_os_error();
                say!("cannot close what was left open: {err}");
            }
        }
    };
    match kept.and_then(|kept| u32::try_from(kept).ok()) {
        Some(kept) => {
            close(3, kept.saturating_sub(1));
            close(kept.saturating_add(1).max(3), u32::MAX);
        }
        None => close(3, u32::MAX),
    }
}

/// Of the environment, leave what `is_kept`.
///
/// # Safety
///
/// This process has one thread.
pub unsafe fn keep_variables(is_kept: impl Fn(&str) -> bool) {
    let all: Vec<OsString> = std::env::vars_os().map(|(name, _)| name).collect();
    for name in all {
        if !name.to_str().is_some_and(&is_kept) {
            // SAFETY: as above.
            unsafe { std::env::remove_var(name) };
        }
    }
}

/// The full name of whom this process belongs to, if they have given one.
pub fn full_name() -> Option<String> {
    let uid = rustix::process::getuid().as_raw();
    // SAFETY: as in [`user_name`].
    let all = unsafe {
        let entry = libc::getpwuid(uid).as_ref()?;
        if entry.pw_gecos.is_null() {
            return None;
        }
        CStr::from_ptr(entry.pw_gecos)
            .to_string_lossy()
            .into_owned()
    };
    name_of(&all)
}

/// What follows the first comma is where they are to be found.
fn name_of(all: &str) -> Option<String> {
    let name = all.split(',').next().unwrap_or_default().trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// The name of whom this process belongs to.
pub fn user_name() -> Option<CString> {
    let uid = rustix::process::getuid().as_raw();
    // SAFETY: what it gives is there until the next such call, and no other thread makes one.
    unsafe {
        let entry = libc::getpwuid(uid).as_ref()?;
        (!entry.pw_name.is_null()).then(|| CStr::from_ptr(entry.pw_name).to_owned())
    }
}
