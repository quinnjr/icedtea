//! Hermetic tests for the session launcher helpers. No systemd, no D-Bus,
//! no Wayland: `busctl`/`systemctl` are faked on `PATH`, and the Wayland
//! socket is a real `UnixListener` in a temp runtime dir.

use std::fs;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;

fn wait_script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("launch/icedtea-wait")
}

fn tmpdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("icedtea-wait-test-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// A fake executable that records its argv (one arg per line) to `out`.
fn fake_tool(dir: &Path, name: &str, out: &Path, exit: i32) {
    let path = dir.join(name);
    fs::write(
        &path,
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> '{}'; done\nexit {exit}\n",
            out.display()
        ),
    )
    .expect("write fake tool");
    let mut perm = fs::metadata(&path).expect("stat").permissions();
    use std::os::unix::fs::PermissionsExt as _;
    perm.set_mode(0o755);
    fs::set_permissions(&path, perm).expect("chmod");
}

#[test]
fn wayland_mode_succeeds_once_a_socket_exists() {
    let runtime = tmpdir("wayland-ok");
    let _listener = UnixListener::bind(runtime.join("wayland-9")).expect("bind socket");
    let out = Command::new(wait_script())
        .arg("wayland")
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("ICEDTEA_WAIT_TIMEOUT", "2")
        .output()
        .expect("run");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "wayland-9");
    let _ = fs::remove_dir_all(&runtime);
}

/// The socket of a compositor that crashed is still there when its successor
/// starts, under this name or another.
#[test]
fn wayland_mode_passes_over_a_socket_nobody_serves() {
    let runtime = tmpdir("wayland-stale");
    // Closed, but not unlinked.
    drop(UnixListener::bind(runtime.join("wayland-0")).expect("bind socket"));
    let _live = UnixListener::bind(runtime.join("wayland-1")).expect("bind socket");
    let out = Command::new(wait_script())
        .arg("wayland")
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("ICEDTEA_WAIT_TIMEOUT", "2")
        .output()
        .expect("run");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "wayland-1");
    let _ = fs::remove_dir_all(&runtime);
}

/// libwayland gives up on a socket name whose lock somebody holds, for however
/// short a time: the compositor would come back under another name.
#[test]
fn waiting_never_holds_the_lock_a_compositor_needs() {
    let runtime = tmpdir("wayland-lock");
    drop(UnixListener::bind(runtime.join("wayland-0")).expect("bind socket"));
    let lock = fs::File::create(runtime.join("wayland-0.lock")).expect("lock file");
    let mut waiters: Vec<_> = (0..3)
        .map(|_| {
            Command::new(wait_script())
                .arg("wayland")
                .env("XDG_RUNTIME_DIR", &runtime)
                .env("ICEDTEA_WAIT_TIMEOUT", "1")
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("run")
        })
        .collect();
    while waiters
        .iter_mut()
        .any(|waiter| waiter.try_wait().expect("wait").is_none())
    {
        lock.try_lock().expect("nobody else locks it");
        lock.unlock().expect("unlock");
    }
    let _ = fs::remove_dir_all(&runtime);
}

#[test]
fn wayland_mode_times_out_with_a_message() {
    let runtime = tmpdir("wayland-none");
    let out = Command::new(wait_script())
        .arg("wayland")
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("ICEDTEA_WAIT_TIMEOUT", "1")
        .output()
        .expect("run");
    assert!(!out.status.success(), "an absent socket must fail the unit");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("no Wayland socket"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = fs::remove_dir_all(&runtime);
}

#[test]
fn name_mode_matches_a_bus_owner() {
    let dir = tmpdir("name-ok");
    let runtime = dir.join("runtime");
    fs::create_dir_all(&runtime).expect("runtime dir");
    let tools = dir.join("bin");
    fs::create_dir_all(&tools).expect("tools dir");
    // `busctl --user list --no-legend` prints one name per line, first column.
    fs::write(
        tools.join("busctl"),
        "#!/bin/sh\nprintf 'org.freedesktop.DBus  42  :1.1\\n'\nprintf 'org.example.Fake  7  :1.2\\n'\n",
    )
    .expect("fake busctl");
    use std::os::unix::fs::PermissionsExt as _;
    let mut perm = fs::metadata(tools.join("busctl"))
        .expect("stat")
        .permissions();
    perm.set_mode(0o755);
    fs::set_permissions(tools.join("busctl"), perm).expect("chmod");
    let path = format!(
        "{}:{}",
        tools.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = Command::new(wait_script())
        .arg("name")
        .arg("org.example.Fake")
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("PATH", path)
        .env("ICEDTEA_WAIT_TIMEOUT", "2")
        .output()
        .expect("run");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn name_mode_times_out_when_unowned() {
    let dir = tmpdir("name-none");
    let runtime = dir.join("runtime");
    fs::create_dir_all(&runtime).expect("runtime dir");
    let tools = dir.join("bin");
    fs::create_dir_all(&tools).expect("tools dir");
    fs::write(
        tools.join("busctl"),
        "#!/bin/sh\nprintf 'org.freedesktop.DBus  42  :1.1\\n'\n",
    )
    .expect("fake busctl");
    use std::os::unix::fs::PermissionsExt as _;
    let mut perm = fs::metadata(tools.join("busctl"))
        .expect("stat")
        .permissions();
    perm.set_mode(0o755);
    fs::set_permissions(tools.join("busctl"), perm).expect("chmod");
    let path = format!(
        "{}:{}",
        tools.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = Command::new(wait_script())
        .arg("name")
        .arg("org.icedtea.Absent")
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("PATH", path)
        .env("ICEDTEA_WAIT_TIMEOUT", "1")
        .output()
        .expect("run");
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("not owned"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn wayland_env_mode_publishes_the_socket_name() {
    let dir = tmpdir("env");
    let runtime = dir.join("runtime");
    fs::create_dir_all(&runtime).expect("runtime dir");
    let _listener = UnixListener::bind(runtime.join("wayland-3")).expect("bind socket");
    let tools = dir.join("bin");
    fs::create_dir_all(&tools).expect("tools dir");
    let recorded = dir.join("systemctl.argv");
    fake_tool(&tools, "systemctl", &recorded, 0);
    let path = format!(
        "{}:{}",
        tools.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = Command::new(wait_script())
        .arg("wayland-env")
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("PATH", path)
        .env("ICEDTEA_WAIT_TIMEOUT", "2")
        .output()
        .expect("run");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let argv = fs::read_to_string(&recorded).expect("systemctl was called");
    let lines: Vec<&str> = argv.lines().collect();
    assert!(
        lines.contains(&"--user")
            && lines.contains(&"set-environment")
            && lines.contains(&"WAYLAND_DISPLAY=wayland-3"),
        "systemctl argv was {argv:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn name_mode_ignores_activatable_names() {
    let dir = tmpdir("name-activatable");
    let runtime = dir.join("runtime");
    fs::create_dir_all(&runtime).expect("runtime dir");
    let tools = dir.join("bin");
    fs::create_dir_all(&tools).expect("tools dir");
    // An activatable service appears in column 1 but owns no connection: the
    // connection column reads `(activatable)`. It must not count as ready.
    fs::write(
        tools.join("busctl"),
        "#!/bin/sh\nprintf 'org.freedesktop.DBus  42  :1.1\\n'\nprintf 'org.icedtea.Absent  -  -  -  (activatable) -  -  -\\n'\n",
    )
    .expect("fake busctl");
    use std::os::unix::fs::PermissionsExt as _;
    let mut perm = fs::metadata(tools.join("busctl"))
        .expect("stat")
        .permissions();
    perm.set_mode(0o755);
    fs::set_permissions(tools.join("busctl"), perm).expect("chmod");
    let path = format!(
        "{}:{}",
        tools.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = Command::new(wait_script())
        .arg("name")
        .arg("org.icedtea.Absent")
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("PATH", path)
        .env("ICEDTEA_WAIT_TIMEOUT", "1")
        .output()
        .expect("run");
    assert!(
        !out.status.success(),
        "an activatable-but-unowned name must not count as ready"
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("not owned"));
    let _ = fs::remove_dir_all(&dir);
}

/// Run the session's start script against a `systemctl` that says whether the
/// session is running already, and return what else it was asked.
fn session_start(tag: &str, is_running: bool, id: Option<&str>) -> String {
    session_start_of(tag, is_running, id, Some("icedtea"))
}

/// [`session_start`], in a login that is to `desktop`. The answer begins with the name that was
/// there to import.
fn session_start_of(
    tag: &str,
    is_running: bool,
    id: Option<&str>,
    desktop: Option<&str>,
) -> String {
    let dir = tmpdir(tag);
    let runtime = dir.join("runtime");
    fs::create_dir_all(&runtime).expect("runtime dir");
    let logout = runtime.join("icedtea-session-Quit.lock");
    fs::write(&logout, "c1 :1.5").expect("write");
    let tools = dir.join("bin");
    fs::create_dir_all(&tools).expect("tools dir");
    let recorded = dir.join("systemctl.argv");
    let status = i32::from(!is_running);
    let script = format!(
        "#!/bin/sh\ncase \"$*\" in\n*is-active*) exit {status};;\n\
         *import-environment*) echo \"desktop $XDG_CURRENT_DESKTOP\" >> {to};;\nesac\n\
         printf '%s\\n' \"$@\" >> {to}\n",
        to = recorded.display()
    );
    let tool = tools.join("systemctl");
    fs::write(&tool, script).expect("write");
    let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    fs::set_permissions(&tool, executable).expect("chmod");
    let path = format!(
        "{}:{}",
        tools.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("launch/icedtea-session-start");
    let mut start = Command::new(script);
    start.env("XDG_RUNTIME_DIR", &runtime).env("PATH", path);
    match id {
        Some(id) => start.env("XDG_SESSION_ID", id),
        None => start.env_remove("XDG_SESSION_ID"),
    };
    match desktop {
        Some(desktop) => start.env("XDG_CURRENT_DESKTOP", desktop),
        None => start.env_remove("XDG_CURRENT_DESKTOP"),
    };
    let out = start.output().expect("run");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // One that runs may yet have to be told of its lost logout. A new one has none.
    assert_eq!(logout.exists(), is_running, "{tag}");
    let argv = fs::read_to_string(&recorded).expect("systemctl was called");
    let _ = fs::remove_dir_all(&dir);
    argv
}

/// Run the start script to its end, where `--wait` returns `wait`, and the target is in each of
/// `states` in turn when it is asked for, the last one from then on. `-` is no answer. Returns
/// its status, how often it asked and how often it slept, and how often it started the target.
fn session_end(tag: &str, wait: i32, states: &[&str]) -> (Option<i32>, usize, usize, usize) {
    let dir = tmpdir(tag);
    let at = |name: &str| dir.join(name).display().to_string();
    fs::write(at("states"), states.join("\n") + "\n").expect("write");
    let systemctl = format!(
        "#!/bin/sh\ncase \"$*\" in\n\
         *--quiet*) exit 3;;\n\
         *is-active*)\n\
         echo >> {asked}; n=$(wc -l < {asked}); state=$(sed -n \"${{n}}p\" {states})\n\
         [ -n \"$state\" ] || state=$(tail -n 1 {states})\n\
         [ \"$state\" != - ] || {{ echo 'Failed to connect' >&2; exit 1; }}\n\
         echo \"$state\"; [ \"$state\" = active ] || exit 3;;\n\
         *--wait*) echo >> {started}; exit {wait};;\nesac\n",
        asked = at("asked"),
        states = at("states"),
        started = at("started"),
    );
    let sleep = format!("#!/bin/sh\necho >> {}\n", at("slept"));
    for (name, script) in [("systemctl", systemctl), ("sleep", sleep)] {
        fs::write(at(name), script).expect("write");
        let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        fs::set_permissions(at(name), executable).expect("chmod");
    }
    let path = std::env::var("PATH").unwrap_or_default();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("launch/icedtea-session-start");
    let out = Command::new("timeout")
        .arg("20")
        .arg(script)
        .env("XDG_RUNTIME_DIR", &dir)
        .env("PATH", format!("{}:{path}", dir.display()))
        .output()
        .expect("run");
    let count = |name: &str| fs::read_to_string(at(name)).map_or(0, |all| all.lines().count());
    let counts = (count("asked"), count("slept"), count("started"));
    let _ = fs::remove_dir_all(&dir);
    (out.status.code(), counts.0, counts.1, counts.2)
}

/// The login session is closed when the script ends. That is when the desktop has, and not when
/// only the bus went over which it waits.
// Mutation checks: end with --wait; end with the first that does not answer, or never; take the
// silences together; start it again; ask without a pause.
#[test]
fn the_start_script_ends_when_the_session_has() {
    let silent = |times: usize| vec!["-"; times];
    let nine = [silent(9), vec!["active"], silent(9), vec!["inactive"]].concat();
    for (tag, wait, states, status, asked) in [
        // As ever: nobody has to ask.
        ("end-logout", 0, vec!["inactive"], 0, 0),
        // It did not start, or gave up.
        ("end-failed", 1, vec!["failed"], 1, 1),
        // The bus went and the target with it, or was away while it ended.
        ("end-both", 1, vec!["inactive"], 1, 1),
        ("end-stops", 1, vec!["deactivating", "inactive"], 0, 2),
        // The bus went, and came back or not.
        (
            "end-bus",
            1,
            vec!["active", "active", "active", "inactive"],
            0,
            4,
        ),
        (
            "end-starts",
            1,
            vec!["activating", "active", "inactive"],
            0,
            3,
        ),
        // The manager was replaced, more than once.
        ("end-reexec", 1, nine, 0, 20),
        // It is gone.
        ("end-manager", 1, silent(1), 1, 10),
        ("end-later", 1, vec!["active", "-"], 0, 11),
    ] {
        let slept = asked.max(1) - 1;
        assert_eq!(
            session_end(tag, wait, &states),
            (Some(status), asked, slept, 1),
            "{tag}"
        );
    }
}

/// Without a login session, the user manager may still know the id of an earlier one. To the
/// session daemon that is a login that is gone, for which it would end the desktop.
// Mutation checks: do not unset it; unset it also if there is one, or if the desktop runs.
#[test]
fn an_id_of_an_earlier_login_is_not_left_to_the_session() {
    for (tag, is_running, id, unsets) in [
        ("id-none", false, None, true),
        ("id-empty", false, Some(""), true),
        ("id", false, Some("c1"), false),
        ("id-second", true, None, false),
    ] {
        let argv = session_start(tag, is_running, id);
        assert_eq!(
            argv.contains("unset-environment\nXDG_SESSION_ID"),
            unsets,
            "{tag}: {argv}"
        );
    }
}

/// The user manager is told which desktop it is before any of it starts, and no longer when it
/// is over: xdg-desktop-portal goes by that. One that is left over is stopped, as it can only
/// be started within the session. What has failed of it is forgotten before and after.
// Mutation checks: leave each of these out of the script; have no name where the login has none;
// do them all for a second login as well.
#[test]
fn the_portal_can_know_the_desktop() {
    for (tag, desktop, name) in [
        ("desktop", Some("icedtea"), "desktop icedtea"),
        (
            "desktop-more",
            Some("icedtea:wlroots"),
            "desktop icedtea:wlroots",
        ),
        ("desktop-none", None, "desktop icedtea"),
        ("desktop-empty", Some(""), "desktop icedtea"),
    ] {
        let argv = session_start_of(tag, false, Some("c1"), desktop);
        let lines: Vec<&str> = argv.lines().collect();
        let at = |arg| lines.iter().position(|line| *line == arg);
        assert_eq!(lines[0], name, "{tag}");
        let imported = at("XDG_CURRENT_DESKTOP").expect("imported");
        let ended = at("stop").expect("stopped");
        assert_eq!(lines[ended + 1], "xdg-desktop-portal.service");
        assert!(imported < ended && Some(ended) < at("start"), "{argv}");
        let clean = at("*xdg-desktop-portal*").expect("reset");
        assert_eq!(lines[clean - 1], "reset-failed");
        assert!(Some(clean) < at("start"), "{argv}");
        let end = &argv[argv.find("--wait").expect("started")..];
        assert!(
            end.contains("reset-failed\n*xdg-desktop-portal*\n")
                && end.ends_with("unset-environment\nXDG_CURRENT_DESKTOP\n"),
            "{argv}"
        );
    }
    let argv = session_start("desktop-second", true, Some("c2"));
    assert!(
        !argv.contains("XDG_CURRENT_DESKTOP") && !argv.contains("xdg-desktop-portal"),
        "{argv}"
    );
}

/// Another login of the same user: the session daemon goes on with its own.
#[test]
fn a_second_login_leaves_the_running_session_its_id() {
    let argv = session_start("start-second", true, Some("c2"));
    assert!(!argv.contains("XDG_SESSION_ID"), "{argv}");
    assert!(argv.contains("icedtea-session.target"), "{argv}");
}

#[test]
fn session_start_imports_environment_then_starts_target() {
    let argv = session_start("start", false, Some("c1"));
    let lines: Vec<&str> = argv.lines().collect();
    assert!(
        lines.contains(&"import-environment")
            && lines.contains(&"XDG_SESSION_TYPE")
            && !lines.contains(&"DISPLAY")
            && lines.contains(&"start")
            && lines.contains(&"--wait")
            && lines.contains(&"icedtea-session.target"),
        "systemctl argv was {argv:?}"
    );
    // Before the start, or a compositor at its start limit is not even tried.
    let at = |arg| lines.iter().position(|line| *line == arg);
    assert!(at("reset-failed").is_some() && at("reset-failed") < at("start"));
}

/// A home without the package xdg-user-dirs, and the script run in it.
struct Home(tempfile::TempDir);

impl Home {
    fn new() -> Self {
        let home = Self(tempfile::tempdir().expect("temp dir"));
        for dir in ["home", "etc", "bin"] {
            fs::create_dir(home.path(dir)).expect("a dir");
        }
        // Only what the script needs, so that the tool is never that of this machine.
        for tool in ["sed", "tail", "mkdir", "mktemp", "mv", "rm"] {
            let real = ["/usr/bin", "/bin"].map(|dir| Path::new(dir).join(tool));
            let real = real.iter().find(|real| real.exists()).expect("coreutils");
            std::os::unix::fs::symlink(real, home.path("bin").join(tool)).expect("a tool");
        }
        home
    }

    fn path(&self, path: &str) -> PathBuf {
        self.0.path().join(path)
    }

    fn login(&self) -> bool {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("launch/icedtea-user-dirs");
        let status = Command::new("/bin/sh")
            .arg(script)
            .env_clear()
            .env("PATH", self.path("bin"))
            .env("HOME", self.path("home"))
            .env("XDG_CONFIG_DIRS", self.path("etc"))
            .status();
        status.expect("run").success()
    }

    /// The folders in the home, and what the file says.
    fn now(&self) -> (Vec<String>, Option<String>) {
        let all = fs::read_dir(self.path("home")).expect("a home").flatten();
        let all = all.map(|entry| entry.file_name().into_string().expect("a name"));
        let mut all: Vec<_> = all.filter(|name| !name.starts_with('.')).collect();
        all.sort();
        let file = fs::read_to_string(self.path("home/.config/user-dirs.dirs"));
        (all, file.ok())
    }
}

const FOLDERS: [&str; 9] = [
    "Desktop",
    "Documents",
    "Downloads",
    "Music",
    "Pictures",
    "Projects",
    "Public",
    "Templates",
    "Videos",
];

/// The folders are made once. What the user does to them, or to the file, stays.
// Mutation check: go on when there is a file.
#[test]
fn the_folders_of_the_user_are_made_once_and_then_left_alone() {
    let home = Home::new();
    fs::create_dir(home.path("home/Music")).expect("a folder");
    fs::write(home.path("home/Music/song"), "x").expect("a file");
    fs::write(home.path("home/Public"), "x").expect("a file in the way");
    assert!(home.login());
    let (all, file) = home.now();
    let file = file.expect("the file");
    assert_eq!(all, FOLDERS);
    assert!(home.path("home/Music/song").exists());
    let lines: Vec<_> = file.lines().filter(|line| !line.starts_with('#')).collect();
    assert_eq!(lines.len(), 8, "a file is no folder: {file}");
    assert!(lines.contains(&"XDG_DOWNLOAD_DIR=\"$HOME/Downloads\""));
    let config = fs::read_dir(home.path("home/.config")).expect("a dir");
    assert_eq!(config.count(), 1, "nothing is left behind");

    fs::remove_dir(home.path("home/Videos")).expect("removed");
    let mine = "XDG_MUSIC_DIR=\"$HOME/\"\n";
    fs::write(home.path("home/.config/user-dirs.dirs"), mine).expect("changed");
    let before = home.now();
    assert!(home.login());
    assert_eq!(home.now(), before);

    let dirs = home.path("home/.config/user-dirs.dirs");
    fs::remove_file(&dirs).expect("removed");
    std::os::unix::fs::symlink("/nonexistent/dirs", &dirs).expect("a link");
    assert!(home.login());
    assert!(!home.path("home/Videos").exists());
}

/// `enabled` in user-dirs.conf, of the system and of the user, who has the last word.
// Mutation check: read them the other way round.
#[test]
fn no_folders_are_made_where_that_is_switched_off() {
    for (system, user, is_on) in [
        (Some("enabled=False\n"), None, false),
        (Some("# enabled=False\n  enabled=True\n"), None, true),
        (Some("enabled=False\n"), Some("enabled=True"), true),
        (
            Some("enabled=True\n"),
            Some("filename_encoding=UTF-8\nenabled=0\n"),
            false,
        ),
        (None, Some("filename_encoding=UTF-8\n"), true),
    ] {
        let home = Home::new();
        fs::create_dir(home.path("home/.config")).expect("a dir");
        for (dir, text) in [("etc", system), ("home/.config", user)] {
            if let Some(text) = text {
                fs::write(home.path(dir).join("user-dirs.conf"), text).expect("a config");
            }
        }
        assert!(home.login());
        let (all, file) = home.now();
        let made = (!all.is_empty(), file.is_some());
        assert_eq!(made, (is_on, is_on), "{system:?} {user:?}");
    }
}

/// The tool does it all where it is installed.
#[test]
fn the_tool_for_the_folders_is_used_where_there_is_one() {
    let home = Home::new();
    let out = home.path("asked");
    fake_tool(&home.path("bin"), "xdg-user-dirs-update", &out, 3);
    assert!(!home.login(), "its failure is told to systemd");
    assert_eq!(home.now(), (Vec::new(), None));
}
