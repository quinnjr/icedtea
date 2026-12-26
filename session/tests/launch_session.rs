//! The units of the session in a systemd of their own: what starts with them, what a crash of the
//! compositor leaves alone, and what a logout ends. The programs are stand-ins, and no unit of
//! the system is there but its targets. Nothing reaches the user's own manager: this one has a
//! runtime directory and a control group to itself.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

mod support;

const WAIT: Duration = Duration::from_secs(20);

/// Moves itself to the group `$1`, and is the rest in a place where that is the only one there is.
const APART: &str = r#"
echo 0 > "$1/cgroup.procs" || exit 1
shift
exec unshare --user --map-current-user --keep-caps --mount --cgroup sh -c '
# Not over another of its kind.
mount -t tmpfs tmpfs /sys/fs/cgroup && mount -t cgroup2 cgroup2 /sys/fs/cgroup || exit 1
exec "$@"' sh "$@"
"#;

/// A control group within the one of the test. All that is in it ends with this.
struct Group(PathBuf);

impl Group {
    fn new() -> Option<Self> {
        let own = fs::read_to_string("/proc/self/cgroup").ok()?;
        let own = own.lines().find_map(|line| line.strip_prefix("0::/"))?;
        let own = Path::new("/sys/fs/cgroup").join(own);
        // Not by the process: another test may have the same number in a namespace of its own.
        let group = tempfile::Builder::new()
            .prefix("icedtea-units-")
            .tempdir_in(own);
        Some(Group(group.ok()?.keep()))
    }

    fn command(&self, program: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", APART, "sh"]).arg(&self.0).arg(program);
        command
    }
}

fn remove_groups(path: &Path) {
    for entry in fs::read_dir(path).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            remove_groups(&entry.path());
        }
    }
    let _ = fs::remove_dir(path);
}

impl Drop for Group {
    fn drop(&mut self) {
        let _ = fs::write(self.0.join("cgroup.kill"), "1");
        let begun = Instant::now();
        while self.0.exists() && begun.elapsed() < WAIT {
            remove_groups(&self.0);
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

struct Manager {
    child: Child,
    runtime: PathBuf,
    // After the child, which it ends.
    _group: Group,
    _dir: tempfile::TempDir,
}

impl Drop for Manager {
    fn drop(&mut self) {
        let _ = fs::write(self._group.0.join("cgroup.kill"), "1");
        let _ = self.child.wait();
    }
}

impl Manager {
    /// `None` where there can be none.
    fn spawn() -> Option<Self> {
        let system = Path::new("/usr/lib/systemd");
        let group = Group::new()?;
        let probe = group.command("true").stderr(Stdio::null()).status();
        if !probe.is_ok_and(|status| status.success()) || !system.join("systemd").exists() {
            return None;
        }
        let dir = tempfile::tempdir().expect("a directory");
        let [units, tools, runtime, empty] = ["units", "tools", "run", "empty"].map(|name| {
            let path = dir.path().join(name);
            fs::create_dir(&path).expect("a directory");
            path
        });
        let ours = Path::new(env!("CARGO_MANIFEST_DIR")).join("launch/units");
        for unit in fs::read_dir(ours).expect("units").flatten() {
            fs::copy(unit.path(), units.join(unit.file_name())).expect("a unit");
        }
        for name in [
            "basic",
            "exit",
            "graphical-session",
            "graphical-session-pre",
            "paths",
            "shutdown",
            "sockets",
            "timers",
        ] {
            let name = format!("{name}.target");
            fs::copy(system.join("user").join(&name), units.join(&name)).expect("a target");
        }
        symlink("basic.target", units.join("default.target")).expect("a link");
        let sleeps = "[Service]\nExecStart=/usr/bin/env sleep 1000\n";
        let part = "PartOf=graphical-session.target\nAfter=graphical-session.target\n";
        for (name, unit) in [
            // As upstream has it since 1.21.0.
            ("xdg-desktop-portal", "Requisite=graphical-session.target\n"),
            // What a user has enabled for any desktop with a Wayland display.
            ("enabled", "ConditionEnvironment=WAYLAND_DISPLAY\n"),
        ] {
            let unit = format!("[Unit]\n{unit}{part}{sleeps}");
            fs::write(units.join(format!("{name}.service")), unit).expect("a unit");
        }
        fs::write(units.join("agent.service"), sleeps).expect("a unit");
        // That of the package, which has it enabled.
        let runs = "[Unit]\nBefore=graphical-session-pre.target\n\
                    [Service]\nType=oneshot\nExecStart=/bin/sh -c ': > %t/theirs'\n";
        fs::write(units.join(USER_DIRS), runs).expect("a unit");
        // They need a display. The start limit is not over before the test is.
        for name in [BACKEND, UNUSED, HELPER, OTHER] {
            let run = "[ ! -e %t/no-display ] || exit 1; exec sleep 1000";
            let unit = format!(
                "[Unit]\n{part}StartLimitIntervalSec=1h\nStartLimitBurst=5\n\
                 [Service]\nExecStart=/bin/sh -c '{run}'\n"
            );
            fs::write(units.join(name), unit).expect("a unit");
        }
        // It never says that it is there.
        let starts = format!("[Unit]\n{part}[Service]\nType=notify\nExecStart=sleep 1000\n");
        fs::write(units.join(STARTING), starts).expect("a unit");
        for (target, unit) in [
            ("graphical-session", "enabled.service"),
            ("graphical-session-pre", "agent.service"),
            ("graphical-session-pre", USER_DIRS),
        ] {
            let wants = units.join(format!("{target}.target.wants"));
            fs::create_dir_all(&wants).expect("a directory");
            symlink(units.join(unit), wants.join(unit)).expect("a link");
        }
        let wait = "[ \"$1\" != wayland-env ] || \
                    while [ -e \"$XDG_RUNTIME_DIR/no-socket\" ]; do sleep 0.02; done; \
                    [ \"$1\" != wayland-env ] || exec systemctl --user set-environment WAYLAND_DISPLAY=wayland-7";
        for name in [
            "clipboard",
            "compositor",
            "notifications",
            "registryd",
            "session",
            "shell",
            "user-dirs",
            "wait",
        ] {
            let body = match name {
                "wait" => wait,
                "user-dirs" => ": > \"$XDG_RUNTIME_DIR/ours\"",
                _ => "exec sleep 1000",
            };
            let tool = tools.join(format!("icedtea-{name}"));
            fs::write(&tool, format!("#!/bin/sh\n{body}\n")).expect("a tool");
            fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).expect("it can be run");
        }
        let start = || {
            group
                .command("/usr/lib/systemd/systemd")
                .arg("--user")
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", &empty)
                .env("XDG_RUNTIME_DIR", &runtime)
                .env("SYSTEMD_UNIT_PATH", &units)
                .env("SYSTEMD_GENERATOR_PATH", &empty)
                .env("SYSTEMD_ENVIRONMENT_GENERATOR_PATH", &empty)
                .env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent")
                .env("SYSTEMD_LOG_TARGET", "console")
                .spawn()
                .expect("systemd")
        };
        // It ends at once, without a word, when all that the user runs has taken every inotify
        // instance there may be (`fs.inotify.max_user_instances`), as many tests at a time can.
        let begun = Instant::now();
        let mut child = start();
        let is_up = || {
            let mut show = Command::new("timeout");
            show.args(["15", "systemctl", "--user", "is-active", "--quiet"]);
            show.arg("basic.target");
            show.env("XDG_RUNTIME_DIR", &runtime);
            show.env_remove("DBUS_SESSION_BUS_ADDRESS");
            show.stderr(Stdio::null())
                .status()
                .expect("systemctl")
                .success()
        };
        while !is_up() {
            let ended = child.try_wait().expect("it can be waited for");
            assert!(begun.elapsed() < WAIT, "the manager: {ended:?}");
            std::thread::sleep(Duration::from_millis(20));
            if ended.is_some() {
                child = start();
            }
        }
        let manager = Manager {
            child,
            runtime,
            _group: group,
            _dir: dir,
        };
        // It has a `PATH` of its own.
        let path = format!("PATH={}:/usr/bin:/bin", tools.display());
        assert!(manager.ctl(&["set-environment", &path]).0);
        Some(manager)
    }

    /// Whether `systemctl` could do it, and what it said.
    fn ctl(&self, args: &[&str]) -> (bool, String) {
        let mut command = Command::new("timeout");
        command.args(["15", "systemctl", "--user"]).args(args);
        command.env("XDG_RUNTIME_DIR", &self.runtime);
        command.env_remove("DBUS_SESSION_BUS_ADDRESS");
        let out = command.output().expect("systemctl");
        let of = if out.status.success() {
            out.stdout
        } else {
            out.stderr
        };
        let said = String::from_utf8_lossy(&of).trim().to_string();
        (out.status.success(), said)
    }

    fn show(&self, unit: &str, property: &str) -> String {
        self.ctl(&["show", "--value", "-p", property, unit]).1
    }

    fn is_active(&self, unit: &str) -> bool {
        self.show(unit, "ActiveState") == "active"
    }

    fn wait_for(&self, what: &str, is_so: impl Fn() -> bool) {
        let begun = Instant::now();
        while !is_so() {
            let units = || {
                self.ctl(&["list-units", "--all", "--plain", "--type=service,target"])
                    .1
            };
            assert!(begun.elapsed() < WAIT, "{what}\n{}", units());
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

const SESSION: &str = "icedtea-session.target";
const COMPOSITOR: &str = "icedtea-compositor.service";
/// Of the portal, and one that no program has asked for.
const BACKEND: &str = "xdg-desktop-portal-gtk.service";
const UNUSED: &str = "xdg-desktop-portal-wlr.service";
const STARTING: &str = "plasma-xdg-desktop-portal-kde.service";
/// Of the portal, but no backend.
const HELPER: &str = "xdg-desktop-portal-rewrite-launchers.service";
/// Not of the portal.
const OTHER: &str = "other.service";
const USER_DIRS: &str = "xdg-user-dirs.service";

// Mutation checks: leave out `BindsTo=graphical-session.target`, its `Before=` or
// `PropagatesStopTo=`, `Wants=graphical-session-pre.target`, or the compositor's `ExecStop=`.
#[test]
fn a_desktop_is_a_graphical_session_from_its_start_to_its_logout() {
    let Some(systemd) = Manager::spawn() else {
        eprintln!("{} no systemd of its own", support::SKIP_MARKER);
        return;
    };
    assert!(
        !systemd.ctl(&["start", "xdg-desktop-portal.service"]).0,
        "no session yet"
    );

    for login in ["the first", "the next"] {
        let started = systemd.ctl(&["start", SESSION]);
        assert!(started.0, "{login}: {}", started.1);
        for unit in [
            "graphical-session.target",
            "graphical-session-pre.target",
            "enabled.service",
            "agent.service",
            "icedtea-shell.service",
        ] {
            systemd.wait_for(unit, || systemd.is_active(unit));
        }
        assert!(
            systemd.ctl(&["start", "xdg-desktop-portal.service"]).0,
            "{login}"
        );
        let since = systemd.show(SESSION, "ActiveEnterTimestampMonotonic");
        let pids = || ["xdg-desktop-portal", "enabled"].map(|unit| systemd.show(unit, "MainPID"));
        let had = pids();

        // The compositor crashes, and is back.
        let old = systemd.show(COMPOSITOR, "MainPID");
        assert!(systemd.ctl(&["kill", "-s", "KILL", COMPOSITOR]).0);
        systemd.wait_for("another compositor", || {
            let new = systemd.show(COMPOSITOR, "MainPID");
            new != "0" && new != old && systemd.is_active(COMPOSITOR)
        });
        assert_eq!(
            systemd.show(SESSION, "ActiveEnterTimestampMonotonic"),
            since
        );
        assert_eq!(pids(), had, "they went on");

        // Somebody has it started again, and the session with it.
        let again = systemd.ctl(&["restart", COMPOSITOR]);
        assert!(again.0, "{login}: {}", again.1);
        for unit in [SESSION, "graphical-session.target", "enabled.service"] {
            systemd.wait_for(unit, || systemd.is_active(unit));
        }
        assert!(
            systemd.ctl(&["start", "xdg-desktop-portal.service"]).0,
            "{login}"
        );

        // And it ends by itself.
        assert!(systemd.ctl(&["kill", "-s", "TERM", COMPOSITOR]).0);
        for unit in [
            SESSION,
            "graphical-session.target",
            "graphical-session-pre.target",
            "xdg-desktop-portal.service",
            "enabled.service",
            "icedtea-shell.service",
            COMPOSITOR,
        ] {
            systemd.wait_for(unit, || systemd.show(unit, "ActiveState") == "inactive");
        }
        assert!(
            !systemd.ctl(&["start", "xdg-desktop-portal.service"]).0,
            "it is over"
        );
    }
}

/// The tool of the package would switch off a folder that is not mounted yet, and its own unit has
/// it run without a look. That is not started in this session, and ours is.
// Mutation check: leave out the `Conflicts=` of icedtea-user-dirs.service.
#[test]
fn the_folders_of_the_user_are_seen_to_by_our_unit_alone() {
    let Some(systemd) = Manager::spawn() else {
        eprintln!("{} no systemd of its own", support::SKIP_MARKER);
        return;
    };
    let started = systemd.ctl(&["start", SESSION]);
    assert!(started.0, "{}", started.1);
    let has_run = |whose: &str| systemd.runtime.join(whose).exists();
    systemd.wait_for("ours", || has_run("ours"));
    // Theirs comes before this, and there is one that would run.
    let before = "graphical-session-pre.target";
    systemd.wait_for(before, || systemd.is_active(before));
    assert!(!has_run("theirs"));
    assert!(systemd.ctl(&["start", USER_DIRS]).0);
    assert!(has_run("theirs"));
}

/// The portal's backend has failed with its display, and again for each program that asked for it
/// before there was another, until systemd starts it no more.
// Mutation checks: leave out the publisher's `ExecStartPost=`, or its `reset-failed` or `start`;
// have it start all that has failed, or a backend that nobody has used; have it restart the portal.
#[test]
fn the_portal_has_its_backends_again_after_a_crash() {
    let Some(systemd) = Manager::spawn() else {
        eprintln!("{} no systemd of its own", support::SKIP_MARKER);
        return;
    };
    let started = systemd.ctl(&["start", SESSION]);
    assert!(started.0, "{}", started.1);
    let portal = "xdg-desktop-portal.service";
    for unit in [portal, BACKEND, HELPER, OTHER] {
        assert!(systemd.ctl(&["start", unit]).0, "{unit}");
    }
    let had = systemd.show(portal, "MainPID");

    let [no_display, no_socket] =
        ["no-display", "no-socket"].map(|name| systemd.runtime.join(name));
    for file in [&no_display, &no_socket] {
        fs::write(file, "").expect("a file");
    }
    for unit in [COMPOSITOR, BACKEND, HELPER, OTHER] {
        assert!(systemd.ctl(&["kill", "-s", "KILL", unit]).0, "{unit}");
    }
    let has_failed = |unit: &str| systemd.show(unit, "ActiveState") == "failed";
    for unit in [BACKEND, OTHER] {
        for _ in 0..5 {
            systemd.wait_for(unit, || has_failed(unit));
            // It has ended by the time that this says it could be started, or not.
            let _ = systemd.ctl(&["start", unit]);
        }
        systemd.wait_for(unit, || has_failed(unit));
    }
    fs::remove_file(&no_display).expect("it was there");
    assert!(!systemd.ctl(&["start", BACKEND]).0, "the start limit");

    fs::remove_file(&no_socket).expect("it was there");
    systemd.wait_for("the backend", || systemd.is_active(BACKEND));
    systemd.wait_for("the publisher", || {
        systemd.is_active("icedtea-wayland-env.service")
    });
    assert_eq!(systemd.show(UNUSED, "ActiveState"), "inactive");
    for unit in [HELPER, OTHER] {
        assert!(has_failed(unit), "{unit} is not to be started");
    }
    assert_eq!(systemd.show(portal, "MainPID"), had, "the portal goes on");
}

/// A backend that is asked for something while the old compositor dumps its core may never notice
/// that this is gone. Only those that were there before the new one are started again.
// Mutation checks: leave out what is active, or what is activating; compare with `-gt`, or not at
// all; have it start a backend that is off, or restart the portal.
#[test]
fn a_backend_does_not_keep_the_display_of_a_compositor_that_crashed() {
    let Some(systemd) = Manager::spawn() else {
        eprintln!("{} no systemd of its own", support::SKIP_MARKER);
        return;
    };
    let started = systemd.ctl(&["start", SESSION]);
    assert!(started.0, "{}", started.1);
    let portal = "xdg-desktop-portal.service";
    for unit in [portal, BACKEND] {
        assert!(systemd.ctl(&["start", unit]).0, "{unit}");
    }
    assert!(systemd.ctl(&["start", "--no-block", STARTING]).0);
    systemd.wait_for(STARTING, || {
        systemd.show(STARTING, "ActiveState") == "activating"
            && systemd.show(STARTING, "MainPID") != "0"
    });
    let pids = || [BACKEND, STARTING].map(|unit| systemd.show(unit, "MainPID"));
    let (old, had) = (pids(), systemd.show(portal, "MainPID"));

    // The same display once more.
    assert!(systemd.ctl(&["restart", "icedtea-wayland-env.service"]).0);
    // Longer than it takes to start them again.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(pids(), old, "their display is the same");

    // It answers no more, and is gone a while later. If the test ends in between, the end of
    // the group is that of a stopped process as well.
    for signal in ["STOP", "KILL"] {
        assert!(systemd.ctl(&["kill", "-s", signal, COMPOSITOR]).0);
        std::thread::sleep(Duration::from_millis(100));
    }
    systemd.wait_for("other backends", || {
        let new = pids();
        (0..2).all(|at| new[at] != "0" && new[at] != old[at])
    });
    assert_eq!(systemd.show(UNUSED, "ActiveState"), "inactive");
    assert_eq!(systemd.show(portal, "MainPID"), had, "the portal goes on");
}
