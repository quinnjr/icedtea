//! `icedtea-locker`, the lock screen of the desktop.
//!
//! The compositor keeps the session locked whatever happens to this program, and the session daemon
//! starts another if it ends. So all that it has to do is to draw, take a password, ask PAM and
//! unlock, and wherever it cannot go on, it ends.
//!
//! ```text
//! icedtea-locker       Wayland, keys, the password, drawing (`screen`, `flow`)
//!  ├─ --look           colours, picture and name (`look`)
//!  └─ --ask            one for each try: PAM, and nothing else (`ask`)
//! ```
//!
//! Only a yes of PAM unlocks: no error, end of a process, time, signal, option or variable does.

/// Say something in the journal. That it cannot be said is no reason to end.
macro_rules! say {
    ($($text:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($text)*);
    }};
}

mod ask;
mod attempt;
mod calendar;
mod child;
mod face;
mod flow;
mod keys;
mod look;
mod paint;
mod pam;
mod screen;
mod secret;
mod service;
mod starts;
mod sys;
mod wire;

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use icedtea_registry_schema::power::{CANNOT_UNLOCK, NO_ANSWER, PAM_DIRECTORIES};

/// Says that the session is locked already, so that there is nothing to lose.
pub const LOCKED: &str = "ICEDTEA_LOCKED";

/// How long PAM may take to start before that is no reason any more to leave the session open.
const CHECK_TAKES: Duration = Duration::from_secs(1);

/// What `--ask` gets of the environment, along with what begins with `LC_`.
const FOR_PAM: [&str; 6] = [
    "PATH",
    "LANG",
    "HOME",
    "USER",
    "XDG_RUNTIME_DIR",
    "KRB5CCNAME",
];
/// And what `--look` gets beyond that, for the registry and for where the pictures are.
const FOR_LOOK: [&str; 3] = ["DBUS_SESSION_BUS_ADDRESS", "XDG_DATA_HOME", "XDG_DATA_DIRS"];
/// And what the locker keeps beyond that. The folders are where fontconfig looks.
const FOR_US: [&str; 6] = [
    "WAYLAND_DISPLAY",
    "TZ",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "XCOMPOSEFILE",
    LOCKED,
];

/// How the locker differs in a test. The program that is shipped has no way to be told any of it.
#[derive(Clone, Default)]
pub struct Setup {
    /// Where the services of PAM are, instead of [`PAM_DIRECTORIES`].
    pub pam_directory: Option<PathBuf>,
    /// Variables that all of its processes keep.
    pub kept: &'static [&'static str],
    /// Look as the plain version does, but work as the other.
    pub is_plain: bool,
}

impl Setup {
    /// The environment of `--ask`.
    fn variables(&self) -> child::Variables {
        variables(|name| self.is_for_pam(name))
    }

    /// The environment of `--look`.
    fn variables_for_look(&self) -> child::Variables {
        variables(|name| self.is_for_pam(name) || FOR_LOOK.contains(&name))
    }

    fn is_for_us(&self, name: &str) -> bool {
        self.is_for_pam(name) || FOR_LOOK.contains(&name) || FOR_US.contains(&name)
    }

    /// What the plain version keeps once the session is locked. No file is found by any of these but
    /// one of the system: those of the user may hang, and be what the last ones have died of.
    fn is_for_plain(&self, name: &str) -> bool {
        name == "LANG" || name.starts_with("LC_") || self.kept.contains(&name)
    }

    fn is_for_pam(&self, name: &str) -> bool {
        FOR_PAM.contains(&name) || name.starts_with("LC_") || self.kept.contains(&name)
    }

    fn pam_directories(&self) -> Vec<PathBuf> {
        match &self.pam_directory {
            Some(directory) => vec![directory.clone()],
            None => PAM_DIRECTORIES.map(PathBuf::from).to_vec(),
        }
    }
}

fn variables(is_kept: impl Fn(&str) -> bool) -> child::Variables {
    std::env::vars_os()
        .filter(|(name, _)| name.to_str().is_some_and(&is_kept))
        .collect()
}

/// Be the program. This is all of its `main`, and returns the status to exit with.
///
/// Without an argument it locks. With `--check` it says whether it could unlock, by its status.
pub fn run(setup: &Setup) -> u8 {
    sys::abort_on_panic();
    let arguments: Vec<OsString> = std::env::args_os().skip(1).collect();
    match arguments.first().and_then(|first| first.to_str()) {
        Some(ask::ASK) => return ask::run(setup, &arguments[1..]),
        Some(look::LOOK) => return look::run(&arguments[1..]),
        Some(ask::CHECK) if arguments.len() == 1 => {}
        None if arguments.is_empty() => {}
        _ => {
            say!("usage: icedtea-locker [--check]");
            return 2;
        }
    }
    if let Err(err) = sys::keep_private() {
        say!("cannot keep the password private: {err}");
        return 1;
    }
    sys::reset_signals();
    sys::ignore_broken_pipes();
    sys::close_inherited(None);
    // With `WAYLAND_DEBUG`, each key would be in the journal.
    // SAFETY: there is one thread, as this is where `main` begins.
    unsafe {
        sys::keep_variables(|name| setup.is_for_us(name));
    }
    if !arguments.is_empty() {
        return match can_unlock(setup) {
            Ok(true) => 0,
            Ok(false) => NO_ANSWER,
            Err(status) => status,
        };
    }
    let is_locked = std::env::var_os(LOCKED).is_some_and(|value| value == "1");
    if !is_locked && let Err(status) = can_unlock(setup) {
        say!("not locked, as nobody could unlock it");
        return status;
    }
    sys::alarm(screen::TURN);
    let starts = starts::Starts::count(is_locked);
    match screen::lock(setup, &starts) {
        Ok(()) => 0,
        Err(err) => {
            say!("{err}");
            1
        }
    }
}

/// Whether PAM has answered in time that it could say yes to someone, as far as that is known
/// without a password. No answer is no reason to stay open. If it could not, or cannot be asked, the
/// error is the status to exit with.
fn can_unlock(setup: &Setup) -> Result<bool, u8> {
    match attempt::check(setup, CHECK_TAKES) {
        Ok(Some(true)) => Ok(true),
        Ok(Some(false)) => Err(CANNOT_UNLOCK),
        Ok(None) => {
            say!("PAM takes long to start");
            Ok(false)
        }
        Err(err) => {
            say!("cannot start --ask: {err}");
            Err(1)
        }
    }
}
