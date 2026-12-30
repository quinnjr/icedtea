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

/// The services look for pointers where the compositor and Settings do, for as long as the session
/// is there, and where the user said if they have.
// Mutation checks: leave out a dir, or their order; set it over another; take back another.
#[test]
fn the_services_find_the_pointers_that_there_are_to_choose_from() {
    let dir = tmpdir("cursor-path");
    let runtime = dir.join("runtime");
    fs::create_dir_all(&runtime).expect("runtime dir");
    let _listener = UnixListener::bind(runtime.join("wayland-3")).expect("bind socket");
    let tools = dir.join("bin");
    fs::create_dir_all(&tools).expect("tools dir");
    let recorded = dir.join("systemctl.argv");
    fake_tool(&tools, "systemctl", &recorded, 0);
    let path = std::env::var("PATH").unwrap_or_default();
    let path = format!("{}:{path}", tools.display());
    let asked = |mode: &str, vars: &[(&str, &str)]| {
        let _ = fs::remove_file(&recorded);
        let mut wait = Command::new(wait_script());
        for name in ["HOME", "XDG_DATA_HOME", "XDG_DATA_DIRS", "XCURSOR_PATH"] {
            wait.env_remove(name);
        }
        wait.arg(mode).envs(vars.iter().copied());
        wait.env("XDG_RUNTIME_DIR", &runtime).env("PATH", &path);
        let out = wait.env("ICEDTEA_WAIT_TIMEOUT", "2").output().expect("run");
        assert!(out.status.success(), "{out:?}");
        fs::read_to_string(&recorded).unwrap_or_default()
    };
    let home = ("HOME", "/home/a b");
    for vars in [
        vec![],
        vec![home],
        vec![home, ("XDG_DATA_HOME", "/data/")],
        vec![home, ("XDG_DATA_DIRS", "/one/:/usr/share/::/t*o")],
        vec![("HOME", "/co:lon"), ("XDG_DATA_DIRS", "/one")],
    ] {
        let of = |name: &str| {
            let mut all = vars.iter();
            all.find_map(|(key, value)| (*key == name).then(|| (*value).to_string()))
        };
        let ours = icedtea_icons::theme::IconEnv {
            home: of("HOME"),
            xdg_data_home: of("XDG_DATA_HOME"),
            xdg_data_dirs: of("XDG_DATA_DIRS"),
            ..Default::default()
        };
        let ours = ours.pointer_path();
        let said = asked("wayland-env", &vars);
        let wanted = format!("XCURSOR_PATH={ours}");
        assert!(said.lines().any(|line| line == wanted), "{said}\n{wanted}");
        let with = [vars, vec![("XCURSOR_PATH", &*ours)]].concat();
        let said = asked("cursor-path-end", &with);
        assert!(said.contains("unset-environment\nXCURSOR_PATH"), "{said}");
    }
    let theirs = [home, ("XCURSOR_PATH", "/theirs")];
    assert!(!asked("wayland-env", &theirs).contains("XCURSOR_PATH"));
    assert_eq!(asked("cursor-path-end", &theirs), "");
    let _ = fs::remove_dir_all(&dir);
}

/// X11 programs that the compositor does not start itself find Xwayland too.
// Mutation check: do not read the file, or leave the display of another session.
#[test]
fn wayland_env_mode_publishes_the_x11_display_if_there_is_one() {
    for (name, says) in [
        (
            Some(":7"),
            "set-environment\nWAYLAND_DISPLAY=wayland-3\nDISPLAY=:7\n",
        ),
        (None, "unset-environment\nDISPLAY\n"),
    ] {
        let dir = tmpdir(name.map_or("no-x11", |_| "x11"));
        let unit = dir.join("runtime/icedtea-compositor");
        let tools = dir.join("bin");
        for new in [&unit, &tools] {
            fs::create_dir_all(new).expect("a directory");
        }
        let _listener = UnixListener::bind(dir.join("runtime/wayland-3")).expect("bind socket");
        if let Some(name) = name {
            fs::write(unit.join("x11-display"), name).expect("write");
        }
        let recorded = dir.join("systemctl.argv");
        fake_tool(&tools, "systemctl", &recorded, 0);
        let path = std::env::var("PATH").unwrap_or_default();
        let out = Command::new(wait_script())
            .arg("wayland-env")
            .env("XDG_RUNTIME_DIR", dir.join("runtime"))
            .env("PATH", format!("{}:{path}", tools.display()))
            .env("ICEDTEA_WAIT_TIMEOUT", "2")
            .output()
            .expect("run");
        assert!(out.status.success(), "{out:?}");
        let argv = fs::read_to_string(&recorded).expect("systemctl was called");
        assert!(argv.contains(says), "{argv}");
        let _ = fs::remove_dir_all(&dir);
    }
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
    session_start_with(tag, is_running, id, desktop, &[])
}

/// The same with these of the locale set, and no others.
fn session_start_with(
    tag: &str,
    is_running: bool,
    id: Option<&str>,
    desktop: Option<&str>,
    locale: &[(&str, &str)],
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
    for (name, _) in std::env::vars_os() {
        let text = name.to_string_lossy();
        if text.starts_with("LANG") || text.starts_with("LC_") {
            start.env_remove(&name);
        }
    }
    start.envs(locale.iter().copied());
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

/// The user's folders get their names by it. Without a name, `import-environment` takes all.
// Mutation checks: leave out the import, or the look whether there is any.
#[test]
fn the_language_of_the_login_is_that_of_the_session() {
    let set = [("LANG", "de_DE.UTF-8"), ("LC_TIME", "C"), ("LC_ALL", "")];
    let argv = session_start_with("locale", false, Some("c1"), None, &set);
    // What an earlier login has left goes first, and what is empty here is not set.
    let (before, imported) = argv.rsplit_once("import-environment\n").expect("imported");
    let (_, unset) = before.rsplit_once("unset-environment\n").expect("unset");
    for name in ["LANG", "LANGUAGE", "LC_ALL", "LC_TIME", "LC_MESSAGES"] {
        assert!(unset.lines().any(|line| line == name), "{name}: {argv}");
    }
    let imports: Vec<_> = argv.split("\nimport-environment\n").skip(1).collect();
    assert_eq!(imports.len(), 2, "{argv}");
    let mut names: Vec<_> = imports[1].lines().take(2).collect();
    names.sort();
    assert_eq!(names, ["LANG", "LC_TIME"]);
    assert!(
        !imported.contains("LC_ALL") && !imported.contains("LANGUAGE"),
        "{argv}"
    );
    let argv = session_start("no-locale", false, Some("c1"));
    assert_eq!(argv.matches("\nimport-environment").count(), 1, "{argv}");
    assert!(argv.contains("\nLC_ALL\n"), "{argv}");
    let argv = session_start_with("locale-second", true, Some("c1"), None, &set);
    assert!(!argv.contains("-environment"), "{argv}");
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
        self.login_with(&[])
    }

    fn login_with(&self, env: &[(&str, PathBuf)]) -> bool {
        self.command(env).status().expect("run").success()
    }

    fn command(&self, env: &[(&str, PathBuf)]) -> Command {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("launch/icedtea-user-dirs");
        let mut command = Command::new("/bin/sh");
        command
            .arg(script)
            .env_clear()
            .env("PATH", self.path("bin"))
            .env("HOME", self.path("home"))
            .env("XDG_CONFIG_DIRS", self.path("etc"))
            .envs(env.iter().map(|(name, value)| (name, value)));
        command
    }

    /// Have `script` run instead of one of its tools, with that one as `$real`.
    fn replace(&self, tool: &str, script: &str) {
        let path = self.path("bin").join(tool);
        let real = fs::read_link(&path).expect("a link");
        fs::remove_file(&path).expect("removed");
        let script = format!("#!/bin/sh\nreal='{}'\n{script}\n", real.display());
        fs::write(&path, script).expect("a tool");
        let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        fs::set_permissions(&path, executable).expect("chmod");
    }

    /// The package is installed. Its tool makes the file `asked` when it is run.
    fn have_the_tool(&self, asked: &Path) {
        let tool = self.path("bin/xdg-user-dirs-update");
        fs::write(&tool, format!("#!/bin/sh\n: >'{}'\n", asked.display())).expect("a tool");
        let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        fs::set_permissions(&tool, executable).expect("chmod");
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

/// A folder on a disk that is not mounted yet has its line, which nothing would write later.
#[test]
fn a_link_to_nowhere_is_a_folder_of_the_user() {
    let home = Home::new();
    std::os::unix::fs::symlink("/nonexistent/music", home.path("home/Music")).expect("a link");
    assert!(home.login());
    let file = home.now().1.expect("the file");
    assert!(file.contains("XDG_MUSIC_DIR=\"$HOME/Music\"\n"), "{file}");
}

/// The unit stops it after a while, and kills it if it hangs in a look at a folder.
// Mutation checks: have only the trap for EXIT; make the new file before the folders.
#[test]
fn nothing_is_left_behind_when_it_is_stopped() {
    for (tool, signal) in [("mkdir", "KILL"), ("mv", "TERM")] {
        let home = Home::new();
        fs::create_dir(home.path("home/.config")).expect("a dir");
        home.replace(tool, &format!("kill -{signal} \"$PPID\""));
        assert!(!home.login(), "{tool}");
        let config = fs::read_dir(home.path("home/.config")).expect("a dir");
        assert_eq!(config.count(), 0, "{tool}");
    }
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

/// Of the system's files the first counts, as always with `$XDG_CONFIG_DIRS`.
// Mutation check: have the last one count.
#[test]
fn the_first_of_the_config_dirs_counts() {
    for (first, second, is_on) in [
        ("enabled=False", "enabled=True", false),
        ("enabled=True", "enabled=False", true),
        ("filename_encoding=UTF-8", "enabled=False", false),
        ("enabled=", "enabled=True", false),
    ] {
        let home = Home::new();
        fs::create_dir(home.path("second")).expect("a dir");
        for (dir, text) in [("etc", first), ("second", second)] {
            fs::write(home.path(dir).join("user-dirs.conf"), text).expect("a config");
        }
        let both = format!(
            "{}:{}",
            home.path("etc").display(),
            home.path("second").display()
        );
        assert!(home.login_with(&[("XDG_CONFIG_DIRS", both.into())]));
        assert_eq!(home.now().1.is_some(), is_on, "{first} {second}");
    }
}

/// At the first login others make the same directories, each just before this one does.
// Mutation checks: no `-p` for the config dir; no second look at a folder.
#[test]
fn others_may_make_the_same_folders_meanwhile() {
    let home = Home::new();
    home.replace(
        "mkdir",
        r#"for dir; do :; done; "$real" -p "$dir"; exec "$real" "$@""#,
    );
    assert!(home.login());
    let (all, file) = home.now();
    assert_eq!(all, FOLDERS);
    let file = file.expect("the file");
    assert_eq!(file.matches("_DIR=").count(), 9, "{file}");
}

#[test]
fn the_config_dir_is_made_with_all_that_it_is_in() {
    use std::os::unix::fs::PermissionsExt as _;
    let home = Home::new();
    let config = home.path("home/a/b");
    assert!(home.login_with(&[("XDG_CONFIG_HOME", config.clone())]));
    assert!(config.join("user-dirs.dirs").exists());
    let mode = fs::metadata(&config).expect("made").permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
}

/// Somebody else's file stays, and is not said to be ours.
// Mutation check: say so whatever `mv` did.
#[test]
fn a_file_that_comes_meanwhile_is_kept() {
    for status in [0, 1] {
        let home = Home::new();
        let theirs =
            format!(r#"for to; do :; done; echo theirs >"$to"; "$real" "$@"; exit {status}"#);
        home.replace("mv", &theirs);
        let out = home.command(&[]).output().expect("run");
        assert!(out.status.success(), "{status}");
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(!said.contains("made the user's folders"), "{said}");
        assert_eq!(home.now().1.as_deref(), Some("theirs\n"));
        let config = fs::read_dir(home.path("home/.config")).expect("a dir");
        assert_eq!(config.count(), 1, "nothing is left behind");
    }
}

/// The tool would switch off for good what is not there, and may only not be mounted yet.
// Mutation checks: run it in any case; leave out one of the steps of `configured`, or heed the
// folders that are not in the defaults.
#[test]
fn the_tool_is_not_run_while_a_folder_is_missing() {
    for (line, is_run) in [
        (r#"XDG_MUSIC_DIR="$HOME/there""#, true),
        (r#"XDG_MUSIC_DIR="$HOME/""#, true),
        (r#"XDG_MUSIC_DIR="$HOME""#, true),
        (r#"XDG_MUSIC_DIR="$HOME/a \"b\" \$c" # "x""#, true),
        (r#"XDG_MUSIC_DIR="/usr""#, true),
        // What the tool does not heed either.
        (r#"#XDG_MUSIC_DIR="$HOME/gone""#, true),
        (r#"XDG_MUSIC_DIR="gone""#, true),
        (r#"XDG_MUSIC_DIR="$HOMEgone""#, true),
        ("nonsense", true),
        ("", true),
        (r#"XDG_MUSIC_DIR="$HOME/gone""#, false),
        (r#"  XDG_PROJECTS_DIR="$HOME/gone""#, false),
        // What the tool leaves alone, as its defaults have no such thing.
        (r#"XDG_SCREENSHOTS_DIR="$HOME/gone""#, true),
        (r#"XDG_OLD_DIR="$HOME/gone""#, true),
        (r#"XDG_MUSIC_DIR="$HOME/there/\"""#, false),
        (r#"XDG_MUSIC_DIR="/nonexistent/music""#, false),
        (r#"XDG_MUSIC_DIR="$HOME/~""#, false),
        (r#"XDG_MUSIC_DIR="$HOME/unclosed"#, false),
    ] {
        let home = Home::new();
        let asked = home.path("asked");
        home.have_the_tool(&asked);
        for dir in ["there", ".config", r#"a "b" $c"#] {
            fs::create_dir(home.path("home").join(dir)).expect("a dir");
        }
        let defaults =
            "# OLD=Old\nDESKTOP=Desktop\n PROJECTS = Projects\nMUSIC=Music\nVIDEOS=Videos\n";
        fs::write(home.path("etc/user-dirs.defaults"), defaults).expect("the defaults");
        // The missing one is not the last.
        let text = format!("# comment\n{line}\nXDG_VIDEOS_DIR=\"$HOME/there\"\n");
        let file = home.path("home/.config/user-dirs.dirs");
        fs::write(&file, &text).expect("the file");
        assert!(home.login(), "{line}");
        assert_eq!(asked.exists(), is_run, "{line}");
        assert_eq!(fs::read_to_string(&file).expect("the file"), text);
    }
    // The user's own defaults count alone, and without any the tool does nothing.
    for (system, user, is_run) in [
        (Some("MUSIC=Music\n"), Some("VIDEOS=Videos\n"), true),
        (Some("VIDEOS=Videos\n"), Some("MUSIC=Music"), false),
        (None, None, true),
    ] {
        let home = Home::new();
        let asked = home.path("asked");
        home.have_the_tool(&asked);
        fs::create_dir(home.path("home/.config")).expect("a dir");
        for (dir, text) in [("etc", system), ("home/.config", user)] {
            if let Some(text) = text {
                fs::write(home.path(dir).join("user-dirs.defaults"), text).expect("defaults");
            }
        }
        let file = home.path("home/.config/user-dirs.dirs");
        fs::write(file, "XDG_MUSIC_DIR=\"$HOME/gone\"\n").expect("the file");
        assert!(home.login());
        assert_eq!(asked.exists(), is_run, "{system:?} {user:?}");
    }
    // A link to a disk that is not there.
    let home = Home::new();
    fake_tool(
        &home.path("bin"),
        "xdg-user-dirs-update",
        &home.path("asked"),
        3,
    );
    fs::create_dir(home.path("home/.config")).expect("a dir");
    let link = home.path("home/.config/user-dirs.dirs");
    std::os::unix::fs::symlink("/nonexistent/dirs", link).expect("a link");
    assert!(home.login(), "it was run");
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
