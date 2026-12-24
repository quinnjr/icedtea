//! What `packaging/theming/session-env` does to the user manager's environment, with a manager
//! that writes down what it is told, and has no more than the directories of configuration.

use std::path::Path;
use std::process::Command;

/// A manager with `$FILE` for the user's environment.d and `$HAND` for what it was told.
const SYSTEMCTL: &str = r#"#!/bin/sh
shift
case "$*" in
  show-environment) cat "$HAND" 2>/dev/null || cat "$FILE" 2>/dev/null || : ; exit ;;
  "set-environment XDG_CONFIG_DIRS="*) echo "${2}" >"$HAND" ;;
  "unset-environment XDG_CONFIG_DIRS") rm -f "$HAND" ;;
esac
echo "$*" >>"$TOLD"
"#;

/// Where a user's `XDG_CONFIG_DIRS` comes from.
#[derive(Clone, Copy, PartialEq)]
enum From {
    EnvironmentD,
    Hand,
}

/// The script run at the start and the end of a session, for a user whose environment has `set`
/// of the names that it is about, the directories `from` there. Returns what the manager was told
/// at each.
fn session(set: &[(&str, &str)], from: From) -> [Vec<String>; 2] {
    let dir = tempfile::tempdir().expect("tempdir");
    let told = dir.path().join("told");
    let tool = dir.path().join("systemctl");
    std::fs::write(&tool, SYSTEMCTL).expect("write");
    let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&tool, executable).expect("chmod");
    let path = std::env::var("PATH").unwrap_or_default();
    let (file, hand) = (dir.path().join("file"), dir.path().join("hand"));
    if let Some((name, dirs)) = set.iter().find(|(name, _)| *name == "XDG_CONFIG_DIRS") {
        let to = if from == From::Hand { &hand } else { &file };
        std::fs::write(to, format!("{name}={dirs}\n")).expect("write");
    }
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
            .env("FILE", &file)
            .env("HAND", &hand)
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
    let [start, stop] = session(&[], From::EnvironmentD);
    assert_eq!(
        start,
        [
            "set-environment QT_QPA_PLATFORMTHEME=gtk3",
            "set-environment XCURSOR_THEME=Adwaita",
            "unset-environment XDG_CONFIG_DIRS",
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

// Mutation check: take an empty value for one that is not set, leave out the user's directories, or
// put back what environment.d has, over what the user writes there during the session.
#[test]
fn what_the_user_has_set_stays() {
    let set = [
        ("QT_QPA_PLATFORMTHEME", ""),
        ("XCURSOR_THEME", "Breeze"),
        ("XDG_CONFIG_DIRS", "/opt/a b:/etc/xdg"),
    ];
    let unset = "unset-environment XDG_CONFIG_DIRS";
    let dirs = "set-environment XDG_CONFIG_DIRS=/usr/share/icedtea/xdg:/opt/a b:/etc/xdg";
    let was = "set-environment XDG_CONFIG_DIRS=/opt/a b:/etc/xdg";
    for (from, undone) in [(From::EnvironmentD, unset), (From::Hand, was)] {
        let [start, stop] = session(&set, from);
        assert_eq!(start, [unset, dirs]);
        assert_eq!(stop, [undone]);
    }
}

// Mutation check: read the file without a look whether it is there.
#[test]
fn a_start_that_did_nothing_has_nothing_to_undo() {
    let dir = tempfile::tempdir().expect("tempdir");
    let env = Path::new(env!("CARGO_MANIFEST_DIR")).join("../packaging/theming/session-env");
    let out = Command::new(env)
        .arg("stop")
        .env("RUNTIME_DIRECTORY", dir.path())
        .output()
        .expect("run");
    assert!(out.status.success(), "{out:?}");
}
