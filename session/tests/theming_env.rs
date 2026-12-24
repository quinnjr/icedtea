//! What `packaging/theming/session-env` does to the user manager's environment, with a manager
//! that only writes down what it is told.

use std::path::Path;
use std::process::Command;

/// The script run at the start and the end of a session, for a user whose environment has `set`
/// of the names that it is about. Returns what the manager was told at each.
fn session(set: &[(&str, &str)]) -> [Vec<String>; 2] {
    let dir = tempfile::tempdir().expect("tempdir");
    let told = dir.path().join("told");
    let tool = dir.path().join("systemctl");
    let script = "#!/bin/sh\nshift; echo \"$*\" >> \"$TOLD\"\n";
    std::fs::write(&tool, script).expect("write");
    let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&tool, executable).expect("chmod");
    let path = std::env::var("PATH").unwrap_or_default();
    ["start", "stop"].map(|when| {
        let _ = std::fs::remove_file(&told);
        let env = Path::new(env!("CARGO_MANIFEST_DIR")).join("../packaging/theming/session-env");
        let out = Command::new(env)
            .arg(when)
            .env_remove("QT_QPA_PLATFORMTHEME")
            .env_remove("XCURSOR_THEME")
            .env_remove("XDG_CONFIG_DIRS")
            .envs(set.iter().copied())
            .env("PATH", format!("{}:{path}", dir.path().display()))
            .env("RUNTIME_DIRECTORY", dir.path())
            .env("TOLD", &told)
            .output()
            .expect("run");
        assert!(out.status.success(), "{out:?}");
        let told = std::fs::read_to_string(&told).unwrap_or_default();
        told.lines().map(String::from).collect()
    })
}

// Mutation check: do not undo one of them.
#[test]
fn what_nobody_has_set_is_set_for_the_session_alone() {
    let [start, stop] = session(&[]);
    assert_eq!(
        start,
        [
            "set-environment QT_QPA_PLATFORMTHEME=gtk3",
            "set-environment XCURSOR_THEME=Adwaita",
            "set-environment XDG_CONFIG_DIRS=/usr/share/icedtea/xdg:/etc/xdg",
        ]
    );
    assert_eq!(
        stop,
        [
            "unset-environment QT_QPA_PLATFORMTHEME",
            "unset-environment XCURSOR_THEME",
            "unset-environment XDG_CONFIG_DIRS",
        ]
    );
}

// Mutation check: take an empty value for one that is not set, or leave out the user's directories.
#[test]
fn what_the_user_has_set_stays() {
    let [start, stop] = session(&[
        ("QT_QPA_PLATFORMTHEME", ""),
        ("XCURSOR_THEME", "Breeze"),
        ("XDG_CONFIG_DIRS", "/opt/a b:/etc/xdg"),
    ]);
    let dirs = "set-environment XDG_CONFIG_DIRS=/usr/share/icedtea/xdg:/opt/a b:/etc/xdg";
    assert_eq!(start, [dirs]);
    let was = "set-environment XDG_CONFIG_DIRS=/opt/a b:/etc/xdg";
    assert_eq!(stop, [was]);
}
