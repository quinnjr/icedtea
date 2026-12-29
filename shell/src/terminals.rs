//! Has terminals be light or dark as the desktop is. They ask neither the portal nor GNOME's
//! settings, but the configuration that our packages give them (`packaging/theming/xdg`) reads a
//! file of ours after its own colors, and that says which.
//!
//! A running Alacritty reads it again by itself. A running foot is told by a signal, and only one
//! that has that configuration: a user's own replaces it, and with it goes what is meant here.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;

use icedtea_registry_schema::ColorScheme;
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};

use crate::apps::replace;

/// Where the files are, in the home. It is not `XDG_STATE_HOME`, as neither terminal has
/// variables in its configuration.
const DIR: &str = ".local/state/icedtea";
/// In `XDG_CONFIG_DIRS`, where the terminals find the configuration of our packages.
const CONFIG: &str = "/usr/share/icedtea/xdg";

/// Have them be the last of what is `told`.
pub(crate) fn keep(told: &Receiver<ColorScheme>) {
    let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    let Some(home) = var("HOME") else {
        tracing::warn!("there is no home, so terminals do not hear of the mode");
        return;
    };
    let dir = Path::new(&home).join(DIR);
    let display = var("WAYLAND_DISPLAY").unwrap_or_default();
    let mut is_told = None;
    while let Ok(first) = told.recv() {
        let scheme = told.try_iter().last().unwrap_or(first);
        if is_told == Some(scheme) {
            continue;
        }
        is_told = match tell(&dir, scheme, &display) {
            Ok(()) => Some(scheme),
            Err(err) => {
                tracing::warn!(%err, dir = %dir.display(), "terminals do not hear of the mode");
                None
            }
        };
    }
}

fn tell(dir: &Path, scheme: ColorScheme, display: &OsStr) -> io::Result<()> {
    let name = scheme.name();
    let alacritty = format!(
        "# Written by icedtea at each change between light and dark.\n\
         [general]\n\
         import = [\"/usr/share/icedtea/alacritty/{name}.toml\"]\n"
    );
    let foot = format!(
        "# Written by icedtea at each change between light and dark.\n\
         initial-color-theme={name}\n"
    );
    let alacritty = write(&dir.join("alacritty.toml"), &alacritty).map(drop);
    // One that was started since the last change has it, also if the shell is not the same one. Who
    // has switched a window by hand keeps that until the next.
    let foot = write(&dir.join("foot.ini"), &foot).map(|is_new| {
        if is_new {
            switch_foot(scheme, display);
        }
    });
    alacritty.and(foot)
}

/// Whether it had to be written.
fn write(file: &Path, text: &str) -> io::Result<bool> {
    if std::fs::read(file).is_ok_and(|had| had == text.as_bytes()) {
        return Ok(false);
    }
    replace(file, text)?;
    Ok(true)
}

/// Tell each foot on `display` that has our configuration.
fn switch_foot(scheme: ColorScheme, display: &OsStr) {
    let signal = match scheme {
        ColorScheme::Dark => Signal::USR1,
        ColorScheme::Light => Signal::USR2,
    };
    let Ok(all) = std::fs::read_dir("/proc") else {
        return;
    };
    for entry in all.flatten() {
        let pid = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok());
        let Some(pid) = pid.and_then(Pid::from_raw) else {
            continue;
        };
        // Before the look, so that no other process can have the number by then.
        if let Ok(process) = pidfd_open(pid, PidfdFlags::empty())
            && goes_by_us(&entry.path(), display)
        {
            let _ = pidfd_send_signal(process, signal);
        }
    }
}

/// Whether the process, by its directory in `/proc`, is a foot of this session with our
/// configuration that is ready for the signals: they would end one that is still starting, and any
/// other program. Of another user's nothing of this can be read.
fn goes_by_us(process: &Path, display: &OsStr) -> bool {
    // What a foot starts is a foot too at first, and in the next moment the user's shell. In this
    // order: one that has become the shell in between is no foot by the second look.
    if !has_executed(process) || !is_foot(process) {
        return false;
    }
    let read = |name: &str| std::fs::read(process.join(name)).unwrap_or_default();
    let status = read("status");
    let status = String::from_utf8_lossy(&status);
    let field = |name: &str| {
        let mut lines = status.lines();
        lines.find_map(|line| Some(line.strip_prefix(name)?.trim()))
    };
    let caught = field("SigCgt:").and_then(|mask| u64::from_str_radix(mask, 16).ok());
    let both = [Signal::USR1, Signal::USR2].map(|signal| 1 << (signal.as_raw() - 1));
    if caught.is_none_or(|caught| both.iter().any(|one| caught & one == 0)) {
        return false;
    }
    let environ = read("environ");
    let var = |name: &str| {
        let mut all = environ.split(|byte| *byte == 0);
        let value = all.find_map(|one| one.strip_prefix(name.as_bytes())?.strip_prefix(b"="));
        value
            .filter(|value| !value.is_empty())
            .map(OsStr::from_bytes)
    };
    let dirs = var("XDG_CONFIG_DIRS").unwrap_or_default();
    if var("WAYLAND_DISPLAY") != Some(display)
        || !std::env::split_paths(dirs).any(|dir| dir == Path::new(CONFIG))
    {
        return false;
    }
    let config = var("XDG_CONFIG_HOME").map(PathBuf::from);
    let config = config.or_else(|| Some(Path::new(var("HOME")?).join(".config")));
    if config.is_some_and(|config| config.join("foot/foot.ini").exists()) {
        return false;
    }
    let args = read("cmdline");
    !names_config(args.split(|byte| *byte == 0).skip(1))
}

/// Whether a foot with these arguments was given a configuration. What comes after its own options
/// is a command, with options of its own.
fn names_config<'a>(mut args: impl Iterator<Item = &'a [u8]>) -> bool {
    /// Those with a value, but for the configuration.
    const SHORT: &[u8] = b"otTaDfwWpd";
    const LONG: &str = "override term title app-id class toplevel-tag working-directory font \
        window-size-pixels window-size-chars pty print-pid log-level";
    while let Some(arg) = args.next() {
        let has_value_next = match arg {
            [b'-', b'c', ..] => return true,
            [b'-', b'-', name @ ..] if name.starts_with(b"config") => return true,
            [] | b"-" | b"--" => return false,
            [b'-', b'-', name @ ..] => LONG.split(' ').any(|one| one.as_bytes() == name),
            [b'-', name] => SHORT.contains(name),
            [b'-', ..] => false,
            _ => return false,
        };
        if has_value_next {
            args.next();
        }
    }
    false
}

/// Whether it has begun to run a program since it was forked.
fn has_executed(process: &Path) -> bool {
    /// `PF_FORKNOEXEC` of the kernel.
    const FORKED: u64 = 0x40;
    let stat = std::fs::read(process.join("stat")).unwrap_or_default();
    // The name of the program is in brackets, and may have some itself. The flags are the seventh
    // after it (proc_pid_stat(5)).
    let stat = String::from_utf8_lossy(&stat);
    let flags = stat.rsplit_once(')').and_then(|(_, rest)| {
        let flags = rest.split_ascii_whitespace().nth(6)?;
        flags.parse::<u64>().ok()
    });
    flags.is_some_and(|flags| flags & FORKED == 0)
}

fn is_foot(process: &Path) -> bool {
    let Ok(program) = std::fs::read_link(process.join("exe")) else {
        return false;
    };
    let name = program.file_name().map(OsStr::to_owned);
    let name = name.map(OsString::into_vec).unwrap_or_default();
    // That is what the kernel says of one that was updated since.
    name.strip_suffix(b" (deleted)").unwrap_or(&name) == b"foot"
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command};
    use std::time::{Duration, Instant};

    struct Killed(Child);

    impl Drop for Killed {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn until(what: &str, mut is_so: impl FnMut() -> bool) {
        let begun = Instant::now();
        while !is_so() {
            assert!(
                begun.elapsed() < Duration::from_secs(20),
                "timed out: {what}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The configuration of the packages reads what is written here, and names files that there
    /// are.
    #[test]
    fn the_terminals_read_what_is_written() {
        let theming = Path::new(env!("CARGO_MANIFEST_DIR")).join("../packaging/theming");
        let read = |file: &str| std::fs::read_to_string(theming.join(file)).expect("read");
        let last = |text: &str, line: &str, other: &str| {
            let at = text.find(line).unwrap_or_else(|| panic!("{line}"));
            assert!(at > text.find(other).expect("the usual one"), "{line}");
        };
        let alacritty = format!("\"~/{DIR}/alacritty.toml\"");
        last(&read("xdg/alacritty.toml"), &alacritty, "/dark.toml\"");
        let foot = format!("\ninclude=-~/{DIR}/foot.ini\n");
        last(&read("xdg/foot/foot.ini"), &foot, "\ninitial-color-theme=");
        for scheme in [ColorScheme::Dark, ColorScheme::Light] {
            let name = scheme.name();
            assert!(theming.join(format!("alacritty/{name}.toml")).is_file());
            assert!(read("xdg/foot/foot.ini").contains(&format!("\n[colors-{name}]\n")));
        }
    }

    // Mutation checks: write one scheme for the other; write what is there already.
    #[test]
    fn new_terminals_find_the_mode() {
        let home = tempfile::tempdir().expect("tempdir");
        let dir = home.path().join(DIR);
        let told = |scheme| {
            tell(&dir, scheme, OsStr::new("no-display")).expect("told");
            ["alacritty.toml", "foot.ini"]
                .map(|name| std::fs::read_to_string(dir.join(name)).expect("written"))
        };
        for (scheme, name, other) in [
            (ColorScheme::Light, "light", "dark.toml"),
            (ColorScheme::Dark, "dark", "light.toml"),
        ] {
            let [alacritty, foot] = told(scheme);
            let import = format!("import = [\"/usr/share/icedtea/alacritty/{name}.toml\"]");
            assert!(
                alacritty.contains(&import) && !alacritty.contains(other),
                "{alacritty}"
            );
            assert!(
                foot.contains(&format!("\ninitial-color-theme={name}\n")),
                "{foot}"
            );
        }
        let file = dir.join("foot.ini");
        let written = || {
            std::fs::metadata(&file)
                .expect("there")
                .modified()
                .expect("time")
        };
        let before = written();
        told(ColorScheme::Dark);
        assert_eq!(written(), before, "it was right");
        let mut names: Vec<_> = std::fs::read_dir(&dir).expect("dir").flatten().collect();
        names.sort_by_key(std::fs::DirEntry::file_name);
        assert_eq!(names.len(), 2, "{names:?}");
    }

    // Mutation checks: take a value for the command; look at the command's own options.
    #[test]
    fn a_configuration_is_told_from_the_options_of_the_command() {
        for (args, is_named) in [
            ("", false),
            ("-c /a", true),
            ("-c/a", true),
            ("--config=/a", true),
            ("--config /a", true),
            ("-m -o font=x --config /a", true),
            ("--title x --font=y -c /a", true),
            ("--class x -c /a", true),
            ("--print-pid 3 -c /a", true),
            ("-m", false),
            ("sh -c true", false),
            ("--title x sh -c true", false),
            ("-e vim -c :q", false),
            ("-- -c", false),
            ("--check-config", false),
        ] {
            let split = args.split(' ').filter(|arg| !arg.is_empty());
            assert_eq!(names_config(split.map(str::as_bytes)), is_named, "{args}");
        }
    }

    /// Only a foot that has our configuration and is ready is told: the signal ends others.
    // Mutation checks: leave out any of the conditions in `goes_by_us`; tell it the other scheme;
    // tell it when nothing has changed.
    #[test]
    fn a_running_foot_switches_and_nobody_else_is_told() {
        const READY: &str = r#"trap 'echo dark >>"$LOG"' USR1; trap 'echo light >>"$LOG"' USR2"#;
        // It ends with the directory, also where nobody ends it.
        const WAIT: &str = r#"echo up >>"$LOG"; while [ -e "$LOG" ]; do sleep 0.02; done"#;
        let home = tempfile::tempdir().expect("tempdir");
        let at = |name: &str| home.path().join(name);
        // A shell is the one program that surely is there and can wait for signals.
        for name in ["foot", "bar"] {
            std::fs::copy("/bin/sh", at(name)).expect("a copy");
        }
        std::fs::create_dir_all(at("own/foot")).expect("made");
        std::fs::write(at("own/foot/foot.ini"), "").expect("written");
        std::fs::write(at("ready"), format!("{READY}\n{WAIT}")).expect("written");
        std::fs::write(at("early"), WAIT).expect("written");
        std::fs::write(at("half"), format!("trap : USR1\n{WAIT}")).expect("written");
        std::fs::write(at("starts"), "\"$HOME/foot\" \"$HOME/ready\"\nexit").expect("written");
        std::fs::write(at("forks"), format!("({READY}\n{WAIT}) &\nwait")).expect("written");
        let display = format!("test-{}", std::process::id());
        let start = |log: &str, program: &str, script: &str, var: (&str, &str)| {
            let mut command = Command::new(at(program));
            match script {
                "option" => command.args(["-c", &format!("{READY}\n{WAIT}")]),
                _ => command.arg(at(script)),
            };
            command.env("LOG", at(log)).env("HOME", home.path());
            command.env("XDG_CONFIG_DIRS", format!("/a:{CONFIG}:/etc/xdg"));
            command.env("WAYLAND_DISPLAY", &display);
            command.env_remove("XDG_CONFIG_HOME").env(var.0, var.1);
            Killed(command.spawn().expect("started"))
        };
        let own = at("own");
        let own = own.to_str().expect("a name");
        let none = ("NONE", "");
        let mut others = [
            ("another.log", "bar", "ready", none),
            ("early.log", "foot", "early", none),
            ("half.log", "foot", "half", none),
            ("forked.log", "foot", "forks", none),
            ("option.log", "foot", "option", none),
            ("display.log", "foot", "ready", ("WAYLAND_DISPLAY", "other")),
            ("dirs.log", "foot", "ready", ("XDG_CONFIG_DIRS", "/etc/xdg")),
            ("own.log", "foot", "ready", ("XDG_CONFIG_HOME", own)),
        ]
        .map(|(log, program, script, var)| (log, start(log, program, script, var)));
        // The second as a window that was opened from another.
        let told = ["foot.log", "child.log"];
        let _foot = start(told[0], "foot", "ready", none);
        let _parent = start(told[1], "foot", "starts", none);
        let log = |name: &str| std::fs::read_to_string(at(name)).unwrap_or_default();
        for name in others.iter().map(|other| other.0).chain(told) {
            until(name, || log(name) == "up\n");
        }
        let dir = at(DIR);
        let tell = |scheme| tell(&dir, scheme, OsStr::new(&display)).expect("told");
        tell(ColorScheme::Light);
        until("light", || {
            told.iter().all(|name| log(name) == "up\nlight\n")
        });
        tell(ColorScheme::Light);
        tell(ColorScheme::Dark);
        until("dark", || {
            told.iter().all(|name| log(name) == "up\nlight\ndark\n")
        });
        for (name, child) in &mut others {
            assert_eq!(log(name), "up\n", "{name}");
            let ended = child.0.try_wait().expect("wait");
            assert!(ended.is_none(), "{name} was ended");
        }
    }
}
