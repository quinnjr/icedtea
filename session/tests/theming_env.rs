//! What `packaging/theming/session-env` does to the user manager's environment, with a manager
//! that writes down what it is told, and has no more than the lists of directories.

use std::path::Path;
use std::process::Command;

/// A manager with a file for each list of directories: in `$FILE` as the user's environment.d has
/// it, and in `$HAND` as it was told.
const SYSTEMCTL: &str = r#"#!/bin/sh
shift
case "$*" in
  show-environment)
    for name in XDG_CONFIG_DIRS XDG_DATA_DIRS; do
      cat "$HAND/$name" 2>/dev/null || cat "$FILE/$name" 2>/dev/null || :
    done
    exit ;;
  "set-environment XDG_"*) echo "$2" >"$HAND/${2%%=*}" ;;
  "unset-environment XDG_"*) rm -f "$HAND/$2" ;;
esac
echo "$*" >>"$TOLD"
"#;

/// Where a user's lists of directories come from.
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
    for dir in [&file, &hand] {
        std::fs::create_dir(dir).expect("mkdir");
    }
    for (name, dirs) in set.iter().filter(|(name, _)| name.starts_with("XDG_")) {
        let to = if from == From::Hand { &hand } else { &file };
        std::fs::write(to.join(name), format!("{name}={dirs}\n")).expect("write");
    }
    ["start", "stop"].map(|when| {
        let _ = std::fs::remove_file(&told);
        let env = Path::new(env!("CARGO_MANIFEST_DIR")).join("../packaging/theming/session-env");
        let out = Command::new(env)
            .arg(when)
            .env_remove("QT_QPA_PLATFORMTHEME")
            .env_remove("XDG_CONFIG_DIRS")
            .env_remove("XDG_DATA_DIRS")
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
            "unset-environment XDG_CONFIG_DIRS",
            "set-environment XDG_CONFIG_DIRS=/usr/share/icedtea/xdg:/etc/xdg",
            "unset-environment XDG_DATA_DIRS",
            "set-environment XDG_DATA_DIRS=/usr/share/icedtea/data:/usr/local/share:/usr/share",
        ]
    );
    assert_eq!(
        stop,
        [
            "unset-environment QT_QPA_PLATFORMTHEME",
            "unset-environment XDG_CONFIG_DIRS",
            "unset-environment XDG_DATA_DIRS",
        ]
    );
}

// Mutation check: take an empty value for one that is not set, leave out the user's directories, or
// put back what environment.d has, over what the user writes there during the session.
#[test]
fn what_the_user_has_set_stays() {
    let set = [
        ("QT_QPA_PLATFORMTHEME", ""),
        ("XDG_CONFIG_DIRS", "/opt/a b:/etc/xdg"),
        ("XDG_DATA_DIRS", "/flatpak:/usr/share"),
    ];
    let unset = [
        "unset-environment XDG_CONFIG_DIRS",
        "unset-environment XDG_DATA_DIRS",
    ];
    let dirs = [
        "set-environment XDG_CONFIG_DIRS=/usr/share/icedtea/xdg:/opt/a b:/etc/xdg",
        "set-environment XDG_DATA_DIRS=/usr/share/icedtea/data:/flatpak:/usr/share",
    ];
    let was = [
        "set-environment XDG_CONFIG_DIRS=/opt/a b:/etc/xdg",
        "set-environment XDG_DATA_DIRS=/flatpak:/usr/share",
    ];
    for (from, undone) in [(From::EnvironmentD, unset), (From::Hand, was)] {
        let [start, stop] = session(&set, from);
        assert_eq!(start, [unset[0], dirs[0], unset[1], dirs[1]]);
        assert_eq!(stop, undone);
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
