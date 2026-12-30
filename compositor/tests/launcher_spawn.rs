//! Task 4: `SpawnApp` allowlist D-Bus method.
//!
//! Model-level coverage (the `end_to_end.rs` pattern): drives the real
//! `State::handle_command` exactly as the D-Bus service would, without a
//! real Wayland display, event loop, or session bus.
//!
//! - Unknown app id replies `false` and spawns nothing.
//! - A seeded `.desktop` dir resolves id -> entry -> exec, replies `true`,
//!   and the entry's program actually runs (proven by a sentinel file).
//! - An entry whose `Exec` does not word-split replies `false` and spawns
//!   nothing.
//!
//! Gap (still open): no live D-Bus round-trip exists for `SpawnApp` —
//! `compositor/tests/` has no `live_dbus.rs` harness (unlike
//! `shell/tests/live_dbus.rs` for the clipboard path), so nothing here
//! proves the `SpawnApp` member is exposed on the real bus with the
//! `(string) -> bool` signature the shell's `CompositorProxy` calls. Only
//! the model-level contract (`DbCommand::SpawnApp` -> bool reply) is
//! pinned. Building that harness is out of scope here; this comment is the
//! marker until one exists.

mod support;

use icedtea_compositor::state::State;
use icedtea_contract::{Expiry, OPEN_WITH_LASTS, OPEN_WITH_MOST_STARTS, OpenOutcome};
use icedtea_registry_schema::default_config;
use support::{
    assert_quiescent, open_settings, open_with, seed_touch_entry, spawn_app, tmpdir, wait_for,
    write_entry,
};

fn state_with_app_dir(dir: &std::path::Path) -> State {
    let (tx, _rx) = crossbeam_channel::unbounded();
    let mut state = State::new(default_config(), tx);
    state.set_app_dirs(vec![dir.to_path_buf()]);
    state
}

#[test]
fn spawn_app_unknown_id_returns_false_and_spawns_nothing() {
    let dir = tmpdir("unknown");
    let sentinel = dir.join("should-not-exist");
    let mut state = state_with_app_dir(&dir);

    let ok = spawn_app(&mut state, "no-such-app");
    assert!(!ok, "unknown app id must reply false");

    assert_quiescent("unknown app id must spawn nothing", || !sentinel.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn spawn_app_known_id_spawns_entry_exec() {
    let dir = tmpdir("known");
    let sentinel = dir.join("launched.ok");
    seed_touch_entry(&dir, "probe", &sentinel);
    let mut state = state_with_app_dir(&dir);

    let ok = spawn_app(&mut state, "probe");
    assert!(ok, "known app id must reply true");

    wait_for(&sentinel);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The settings app is told which page it is to show, by a name that is known, and by nothing else.
// Mutation checks: launch it without its page; take each name.
#[test]
fn the_settings_open_on_a_page_that_there_is() {
    let dir = tmpdir("settings");
    // It writes down its arguments.
    let entry = format!(
        "[Desktop Entry]\nName=Settings\nExec=sh -c 'printf %%s \"$*\" >{0}.new; mv {0}.new {0}' sh\n",
        dir.join("args").display()
    );
    write_entry(&dir, icedtea_contract::SETTINGS_APP_ID, &entry);
    let mut state = state_with_app_dir(&dir);
    for (page, args) in [("displays", "--page displays"), ("", "")] {
        assert!(open_settings(&mut state, page), "{page:?}");
        wait_for(&dir.join("args"));
        let given = std::fs::read_to_string(dir.join("args")).expect("what it was started with");
        assert_eq!(given, args);
        std::fs::remove_file(dir.join("args")).expect("it is there");
    }
    for page in ["Displays", "../displays", "displays --x"] {
        assert!(!open_settings(&mut state, page), "{page:?}");
    }
    assert_quiescent("no page, no launch", || !dir.join("args").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Flatpak's dir has only links, each to what an app comes with. One that
/// anybody can write is not launched from there either.
///
/// Mutation check: launch what no link leads to only.
#[test]
fn spawn_app_launches_what_flatpak_exports() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    let dir = tmpdir("flatpak");
    let sentinel = dir.join("launched.ok");
    let real = dir.join("app/org.x.App/stable/export/share/applications");
    let exports = dir.join("exports/share/applications");
    for dir in [&real, &exports] {
        std::fs::create_dir_all(dir).expect("seed a dir");
    }
    seed_touch_entry(&real, "org.x.App", &sentinel);
    symlink("stable", dir.join("app/org.x.App/current")).expect("seed a link");
    let to = "../../../app/org.x.App/current/export/share/applications/org.x.App.desktop";
    symlink(to, exports.join("org.x.App.desktop")).expect("seed a link");
    let may_write = |mode| {
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(real.join("org.x.App.desktop"), mode).expect("a mode");
    };
    let mut state = state_with_app_dir(&exports);

    may_write(0o666);
    assert!(!spawn_app(&mut state, "org.x.App"), "anybody's");
    may_write(0o644);
    assert!(spawn_app(&mut state, "org.x.App"), "flatpak's");

    wait_for(&sentinel);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Task 6: one `State` serves the launcher's back-to-back commands, so a
/// failed lookup must leave later launches working — the e2e's launch half
/// runs on exactly this shared-state path.
#[test]
fn spawn_app_failure_leaves_later_launches_working() {
    let dir = tmpdir("back-to-back");
    let sentinel = dir.join("launched.ok");
    seed_touch_entry(&dir, "probe", &sentinel);
    let mut state = state_with_app_dir(&dir);

    assert!(
        !spawn_app(&mut state, "no-such-app"),
        "unknown app id must reply false"
    );
    assert!(
        spawn_app(&mut state, "probe"),
        "a later known app id must still reply true"
    );

    wait_for(&sentinel);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn spawn_app_unparseable_exec_returns_false_and_spawns_nothing() {
    let dir = tmpdir("unparseable");
    // `""` is a non-empty `Exec` (so the entry parses) that word-splits to
    // zero words (so `parse_spawn_argv` returns `None`).
    std::fs::write(
        dir.join("broken.desktop"),
        "[Desktop Entry]\nName=Broken\nExec=\"\"\n",
    )
    .expect("seed broken.desktop");
    let mut state = state_with_app_dir(&dir);

    let ok = spawn_app(&mut state, "broken");
    assert!(!ok, "unparseable Exec must reply false");

    assert_quiescent(
        "unparseable Exec must spawn nothing (only broken.desktop may exist)",
        || std::fs::read_dir(&dir).expect("read app dir").count() == 1,
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn spawn_app_rejects_traversal_and_non_stem_ids_without_spawning() {
    let dir = tmpdir("traversal");
    let sentinel = dir.join("escaped.ok");
    // A live entry the traversal ids below must NOT be able to reach:
    // `sub/../evil` resolves through the filesystem to this file, so it
    // replies `true` (and touches the sentinel) the moment the file-stem
    // charset guard in `lookup_app_exec` is loosened -- the loud failure
    // that pins the allowlist boundary.
    seed_touch_entry(&dir, "evil", &sentinel);
    // `sub/` exists so `sub/../evil` resolves through the filesystem to
    // the entry above -- without the guard it would reply `true`.
    std::fs::create_dir_all(dir.join("sub")).expect("seed sub dir");
    let mut state = state_with_app_dir(&dir);

    for bad_id in [
        "",
        ".",
        "..",
        "../evil",
        "sub/../evil",
        "/usr/share/applications/probe",
        "a/b",
        "a\\b",
    ] {
        assert!(
            !spawn_app(&mut state, bad_id),
            "traversal/non-stem id {bad_id:?} must reply false"
        );
    }

    assert_quiescent("traversal ids must spawn nothing", || !sentinel.exists());
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .expect("read app dir")
        .map(|entry| {
            entry
                .expect("dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec!["evil.desktop".to_string(), "sub".to_string()],
        "traversal ids must create no new files"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// An app that needs a terminal starts in the configured one, which gets the
/// program and each argument as they are.
// Mutation check: spawn the entry's own program and the log is never written.
#[test]
fn spawn_app_opens_a_terminal_app_in_the_terminal() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tmpdir("terminal");
    let log = dir.join("argv");
    let term = dir.join("term");
    std::fs::write(
        &term,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{0}.new\" && mv \"{0}.new\" \"{0}\"\n",
            log.display()
        ),
    )
    .expect("a terminal");
    std::fs::set_permissions(&term, std::fs::Permissions::from_mode(0o755)).expect("executable");
    std::fs::write(
        dir.join("vim.desktop"),
        "[Desktop Entry]\nName=Vim\nExec=vim \"a  b;\" %F\nTerminal=true\n",
    )
    .expect("seed vim.desktop");
    let (tx, _rx) = crossbeam_channel::unbounded();
    let mut config = default_config();
    config.behavior.terminal = format!("\"{}\" -e", term.display());
    let mut state = State::new(config, tx);
    state.set_app_dirs(vec![dir.to_path_buf()]);
    assert!(spawn_app(&mut state, "vim"));
    wait_for(&log);
    assert_eq!(
        std::fs::read_to_string(&log).expect("the argv"),
        "-e\nvim\na  b;\n"
    );

    let mut config = default_config();
    config.behavior.terminal = "icedtea-no-such-terminal".into();
    let (tx, _rx) = crossbeam_channel::unbounded();
    let mut state = State::new(config, tx);
    state.set_app_dirs(vec![dir.to_path_buf()]);
    assert!(!spawn_app(&mut state, "vim"), "no terminal, no launch");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A file reaches the program of the entry as one word, whatever its name, and it is started in the
/// home. Nothing is started for what is no file, too late, or with a program that takes none.
// Mutation checks: do not check the addresses; go by `shown`; start it wherever the compositor
// is; do not look at the time.
#[test]
fn open_with_hands_over_files_as_they_are() {
    let dir = tmpdir("open-with");
    let out = dir.join("args");
    let write = |id: &str, code: &str, more: &str| {
        let entry = format!(
            "[Desktop Entry]\nName=View\n{more}\nExec=sh -c '(pwd; printf \"%%s|\" \"$@\") >{0}.new; mv {0}.new {0}' sh {code}\n",
            out.display()
        );
        write_entry(&dir, id, &entry);
    };
    write("view", "%F", "NoDisplay=true");
    write("gone", "%F", "Hidden=true");
    write("other", "%F", "OnlyShowIn=KDE;");
    write("missing", "%F", "TryExec=/no/such/program");
    write("clock", "", "");
    write("quoted", "\"%f\"", "");
    let mut state = state_with_app_dir(&dir);
    let soon = || Expiry::after(OPEN_WITH_LASTS);

    let odd = "file:///tmp/a%20%22;touch%20x;%24(id)";
    let opened = open_with(&mut state, "view", &[odd, "file:///b"], soon());
    assert_eq!(opened, (OpenOutcome::Started, 1));
    wait_for(&out);
    let given = std::fs::read_to_string(&out).expect("what it was started with");
    let home = std::env::var("HOME").expect("a home");
    let home = std::fs::canonicalize(home).expect("it is there");
    let expected = format!("{}\n/tmp/a \";touch x;$(id)|/b|", home.display());
    assert_eq!(given, expected);
    std::fs::remove_file(&out).expect("it is there");

    use OpenOutcome::{Late, NoProgram, Refused, TakesNoFiles};
    for (id, address, outcome) in [
        ("view", "/tmp/a", Refused),
        ("view", "--help", Refused),
        ("view", "file://host/a", Refused),
        ("view", "https://example.org/", Refused),
        ("view", "smb://nas/a", TakesNoFiles),
        ("clock", "file:///a", TakesNoFiles),
        ("quoted", "file:///a", TakesNoFiles),
        ("gone", "file:///a", NoProgram),
        ("other", "file:///a", NoProgram),
        ("missing", "file:///a", NoProgram),
        ("../view", "file:///a", NoProgram),
        ("no-such-app", "file:///a", NoProgram),
    ] {
        let ended = open_with(&mut state, id, &[address], soon());
        assert_eq!(ended, (outcome, 0), "{id} {address}");
    }
    assert_eq!(open_with(&mut state, "view", &[], soon()), (Refused, 0));
    let over = Expiry::after(std::time::Duration::ZERO);
    let late = open_with(&mut state, "view", &["file:///a"], over);
    assert_eq!(late, (Late, 0));
    assert_quiescent("nothing to open, no launch", || !out.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Without the user's folder a program starts all the same.
// Mutation check: start it there whether it is there or not.
#[test]
fn open_with_does_without_a_home() {
    let dir = tmpdir("open-homeless");
    // SAFETY: a test has a process of its own, and this one no other thread yet.
    unsafe {
        std::env::set_var("HOME", dir.join("gone"));
    }
    let out = dir.join("folder");
    let entry = format!(
        "[Desktop Entry]\nName=View\nExec=sh -c 'pwd >{0}.new; mv {0}.new {0}' sh %f\n",
        out.display()
    );
    write_entry(&dir, "view", &entry);
    let mut state = state_with_app_dir(&dir);
    let until = Expiry::after(OPEN_WITH_LASTS);
    let opened = open_with(&mut state, "view", &["file:///a"], until);
    assert_eq!(opened, (OpenOutcome::Started, 1));
    wait_for(&out);
    assert_eq!(std::fs::read_to_string(&out).expect("where it is"), "/\n");
    let _ = std::fs::remove_dir_all(&dir);
}

/// One that takes a file at a time is started once for each, in the terminal if it is for one, and
/// it is said how far that came. For too many it is not started at all.
// Mutation checks: start it for the first only; leave the terminal out; have no limit; go on after
// one that failed.
#[test]
fn open_with_starts_one_for_each_file_where_it_must() {
    let dir = tmpdir("open-each");
    let entry = |id: &str, exec: &str| {
        let text = format!("[Desktop Entry]\nName=Edit\nTerminal=true\nExec={exec}\n");
        write_entry(&dir, id, &text);
    };
    entry("edit", &format!("touch {}/%f", dir.display()));
    let state_in = |terminal: &str| {
        let mut config = default_config();
        config.behavior.terminal = terminal.to_string();
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(config, tx);
        state.set_app_dirs(vec![dir.clone()]);
        state
    };
    let soon = || Expiry::after(OPEN_WITH_LASTS);
    let mut state = state_in("env --");
    let both = open_with(&mut state, "edit", &["file:///a", "file:///b"], soon());
    assert_eq!(both, (OpenOutcome::Started, 2));
    wait_for(&dir.join("a"));
    wait_for(&dir.join("b"));
    let many = ["file:///many"; OPEN_WITH_MOST_STARTS + 1];
    let many = open_with(&mut state, "edit", &many, soon());
    assert_eq!(many, (OpenOutcome::Refused, 0));
    let mut state = state_in("/no/such/terminal");
    let none = open_with(&mut state, "edit", &["file:///many"], soon());
    assert_eq!(none, (OpenOutcome::Failed, 0));
    assert_quiescent("none of many", || !dir.join("many").exists());
    let _ = std::fs::remove_dir_all(&dir);
}
