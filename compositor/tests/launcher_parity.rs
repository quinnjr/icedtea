//! Task 4 review drift pin: the compositor keeps its own `.desktop`
//! parse copy (`parse_desktop_exec`, `default_app_dirs` in `state.rs`)
//! instead of depending on the shell crate, so this file feeds both sides
//! the same inputs and asserts the same parse decisions. If either side's
//! rules change without the other, these fail. Do NOT fix that by
//! restructuring into a shared crate (explicitly out of scope) -- update
//! both copies and keep this file green.
//!
//! Also covers the shadowing parity: which copy counts of an app that has an
//! entry in several dirs, on the compositor side (`lookup_app_exec`) and in
//! the launcher-side index (`DesktopIndex`).

use icedtea_compositor::state::{self, LaunchEntry, State};
use icedtea_registry_schema::default_config;

mod support;

use support::{assert_quiescent, spawn_app, tmpdir, wait_for, write_entry};

/// Shell-side decision for one file's text: what launching it takes iff the entry
/// parses, is visible in this desktop and counts as launchable, which is what
/// the launcher offers to pin to the taskbar.
fn shell_decision(id: &str, text: &str) -> Option<LaunchEntry> {
    icedtea_shell::launcher::parse_entry_with_id(id, text)
        .filter(|entry| entry.visible_in(icedtea_shell::launcher::SHOW_IN_ENV))
        .filter(|entry| entry.launchable())
        .map(|entry| LaunchEntry {
            exec: entry.exec,
            terminal: entry.terminal,
        })
}

/// Compositor-side decision for the same input.
fn compositor_decision(text: &str) -> Option<LaunchEntry> {
    state::parse_desktop_exec(text)
}

#[test]
fn parse_decisions_agree_on_both_sides() {
    let cases = [
        // All key types, visible.
        (
            "[Desktop Entry]\nName=Terminal\nExec=gnome-terminal %F\nIcon=t\nCategories=System;\nKeywords=shell;\n",
            Some("gnome-terminal %F".to_string()),
        ),
        // NoDisplay hides.
        (
            "[Desktop Entry]\nName=Hidden\nExec=h\nNoDisplay=true\n",
            None,
        ),
        // So does Hidden, which counts the entry as deleted.
        ("[Desktop Entry]\nName=Gone\nExec=h\nHidden=true\n", None),
        // OnlyShowIn gates on this desktop's name.
        ("[Desktop Entry]\nName=G\nExec=g\nOnlyShowIn=GNOME;\n", None),
        (
            "[Desktop Entry]\nName=I\nExec=i\nOnlyShowIn=icedtea;\n",
            Some("i".to_string()),
        ),
        // NotShowIn gates the other way.
        (
            "[Desktop Entry]\nName=N\nExec=n\nNotShowIn=icedtea;\n",
            None,
        ),
        (
            "[Desktop Entry]\nName=M\nExec=m\nNotShowIn=GNOME;\n",
            Some("m".to_string()),
        ),
        // First occurrence of a plain key wins (empty first Name poisons).
        (
            "[Desktop Entry]\nName=First\nName=Second\nExec=x\n",
            Some("x".to_string()),
        ),
        ("[Desktop Entry]\nName=\nName=Foo\nExec=x\n", None),
        (
            "[Desktop Entry]\nName=Foo\nExec=one\nExec=two\n",
            Some("one".to_string()),
        ),
        // Any locale Name variant counts as a name.
        (
            "[Desktop Entry]\nName=Files\nName[de]=Dateien\nExec=files\n",
            Some("files".to_string()),
        ),
        (
            "[Desktop Entry]\nName[de]=Dateien\nExec=files\n",
            Some("files".to_string()),
        ),
        // Exec field codes stay raw in the launch value on both sides.
        (
            "[Desktop Entry]\nName=F\nExec=foo %f %F %u %U %i %c %k %% bar\n",
            Some("foo %f %F %u %U %i %c %k %% bar".to_string()),
        ),
        // Missing/empty Name or Exec, missing group: unparseable both sides.
        ("[Desktop Entry]\nName=NoExec\n", None),
        ("[Desktop Entry]\nExec=no-name\n", None),
        ("[Desktop Entry]\nName=\nExec=\n", None),
        ("[Other]\nName=X\nExec=x\n", None),
        ("not a desktop file", None),
        // Unknown keys (incl. Type) are ignored leniently by both.
        (
            "[Desktop Entry]\nType=Application\nName=T\nExec=t\n",
            Some("t".to_string()),
        ),
        (
            "[Desktop Entry]\nName=T\nExec=vi\nTerminal=TRUE\n",
            Some("vi".to_string()),
        ),
        (
            "[Desktop Entry]\nName=T\nExec=t\nTerminal=false\n",
            Some("t".to_string()),
        ),
        // TryExec must name an installed program, unless it is empty.
        (
            "[Desktop Entry]\nName=A\nExec=a\nTryExec=sh\n",
            Some("a".to_string()),
        ),
        (
            "[Desktop Entry]\nName=A\nExec=a\nTryExec=\n",
            Some("a".to_string()),
        ),
        (
            "[Desktop Entry]\nName=A\nExec=a\nTryExec=/icedtea/no/such/binary\n",
            None,
        ),
        (
            "[Desktop Entry]\nName=A\nExec=a\nTryExec=icedtea-no-such-binary\n",
            None,
        ),
        // Comments, blank lines, and other groups never leak in.
        (
            "# c\n\n[Desktop Entry]\nName=Foo\n# Name=Wrong\nExec=foo\n\n[Desktop Action X]\nName=Shadow\nExec=shadow\n",
            Some("foo".to_string()),
        ),
    ];
    for (i, (text, expected)) in cases.iter().enumerate() {
        let expected = &expected.as_ref().map(|exec| LaunchEntry {
            exec: exec.clone(),
            terminal: exec == "vi",
        });
        assert_eq!(
            &shell_decision("app", text),
            expected,
            "shell decision, case {i}"
        );
        assert_eq!(
            &compositor_decision(text),
            expected,
            "compositor decision, case {i}"
        );
    }
}

#[test]
fn default_app_dirs_agree_on_both_sides() {
    assert_eq!(
        state::default_app_dirs(),
        icedtea_shell::launcher::default_dirs(),
        "XDG scan roots must stay identical or the two index copies diverge"
    );
}

/// What the user's copy of an entry makes of the system's, on BOTH sides: the
/// first copy that says anything has the last word, so an app the user hid or
/// deleted is neither listed nor launched, and one that is no entry at all is
/// passed over.
// Mutation check: go on after a hidden copy in `entry::counting` or in
// `lookup_app_exec`, or stop at an unreadable one, and a case fails.
#[test]
fn the_same_copy_counts_on_both_sides() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tmpdir("shadow");
    let (sys, user) = (root.join("sys"), root.join("user"));
    std::fs::create_dir_all(&sys).expect("sys dir");
    std::fs::create_dir_all(&user).expect("user dir");
    let ran = |id: &str, whose: &str| root.join(format!("{id}.{whose}"));
    let full = |id: &str, whose: &str, keys: &str| {
        let sentinel = ran(id, whose);
        format!(
            "[Desktop Entry]\nName={whose}\nExec=touch \"{}\"\n{keys}",
            sentinel.display()
        )
    };
    // The user's copy, whether the menu lists the app, and whose copy runs.
    let cases = [
        ("plain", full("plain", "user", ""), true, Some("user")),
        (
            "deleted",
            full("deleted", "user", "Hidden=true\n"),
            false,
            None,
        ),
        (
            "masked",
            "[Desktop Entry]\nHidden=true\n".into(),
            false,
            None,
        ),
        ("off", full("off", "user", "NoDisplay=true\n"), false, None),
        (
            "bareoff",
            "[Desktop Entry]\nNoDisplay=true\n".into(),
            false,
            None,
        ),
        (
            "only",
            full("only", "user", "OnlyShowIn=GNOME;\n"),
            false,
            None,
        ),
        (
            "not",
            full("not", "user", "NotShowIn=icedtea;\n"),
            false,
            None,
        ),
        // Listed, as any app whose program is gone, but the system's is not
        // launched in its name.
        (
            "tried",
            full("tried", "user", "TryExec=icedtea-no-such-binary\n"),
            true,
            None,
        ),
        (
            "noexec",
            "[Desktop Entry]\nName=user\n".into(),
            true,
            Some("sys"),
        ),
        ("noise", "not a desktop file".into(), true, Some("sys")),
    ];
    for (id, text, ..) in &cases {
        write_entry(&user, id, text);
        write_entry(&sys, id, &full(id, "sys", ""));
    }
    // Copies that are not there to be read: a directory, bytes that are no
    // text, a link, and a file with no permission (which root reads anyway).
    for id in ["dir", "bytes", "link", "locked"] {
        write_entry(&sys, id, &full(id, "sys", ""));
    }
    std::fs::create_dir(user.join("dir.desktop")).expect("a directory");
    std::fs::write(
        user.join("bytes.desktop"),
        b"[Desktop Entry]\nName=\xff\nHidden=true\n",
    )
    .expect("no text");
    write_entry(&root, "target", &full("link", "user", ""));
    std::os::unix::fs::symlink(root.join("target.desktop"), user.join("link.desktop"))
        .expect("a link");
    write_entry(&user, "locked", &full("locked", "sys", ""));
    std::fs::set_permissions(
        user.join("locked.desktop"),
        std::fs::Permissions::from_mode(0o000),
    )
    .expect("chmod");
    let unreadable = ["dir", "bytes", "link", "locked"].map(|id| (id, true, Some("sys")));

    let (tx, _rx) = crossbeam_channel::unbounded();
    let mut state = State::new(default_config(), tx);
    let dirs = vec![user, sys];
    state.set_app_dirs(dirs.clone());
    let apps = icedtea_shell::launcher::DesktopIndex::scan(&dirs);
    let cases = cases
        .iter()
        .map(|(id, _, listed, runs)| (*id, *listed, *runs));
    for (id, listed, runs) in cases.chain(unreadable) {
        let entry = apps.iter().find(|entry| entry.id == id);
        assert_eq!(entry.is_some(), listed, "{id}: listed");
        assert_eq!(spawn_app(&mut state, id), runs.is_some(), "{id}: launched");
        if let (Some(whose), Some(entry)) = (runs, entry) {
            assert_eq!(entry.name, whose, "{id}: the copy listed");
            wait_for(&ran(id, whose));
        }
    }
    assert_quiescent("only the copy that counts runs", || {
        !ran("plain", "sys").exists() && !ran("tried", "sys").exists()
    });
    let _ = std::fs::remove_dir_all(&root);
}
