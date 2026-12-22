//! One table of `.desktop` entries, put to everyone that reads them: the Start
//! menu's index, the compositor's launch path and the registry's scan. They
//! share a reader (`icedtea_desktop_entry`) and each has a policy of its own;
//! what they make of an entry between them is pinned here.

use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::Path;

use icedtea_compositor::state::State;
use icedtea_registry_schema::{default_config, scan::scan_applications};

mod support;

use support::{assert_quiescent, spawn_app, tmpdir, wait_for, write_entry};

/// Whose copy of an app each of them goes by, if any: `[menu, compositor,
/// registry]`.
type Taken = [Option<&'static str>; 3];

const NOBODY: Taken = [None; 3];
const USERS: Taken = [Some("user"); 3];
const SYSTEMS: Taken = [Some("sys"); 3];
/// The compositor alone looks whether the app's program is there.
const NOT_INSTALLED: Taken = [Some("user"), None, Some("user")];

/// What the user's copy of an entry is, where the system has a full one.
enum Copy {
    /// A file of just this text.
    Text(&'static str),
    /// A full entry with these lines too.
    With(&'static str),
    /// As `With`, in a file elsewhere with this mode, and a link to it.
    Linked(&'static str, u32),
    /// Something that cannot be read as text.
    Unreadable(fn(&Path)),
}

use Copy::{Linked, Text, Unreadable, With};

const CASES: &[(&str, Copy, Taken)] = &[
    ("plain", With(""), USERS),
    ("typed", With("Type=Application\n"), USERS),
    // Files of other types are in the application dirs too.
    ("service", With("Type=Service\n"), NOBODY),
    (
        "directory",
        Text("[Desktop Entry]\nType=Directory\nName=user\n"),
        NOBODY,
    ),
    // Hidden, one way or another. The system's copy does not stand in.
    ("deleted", With("Hidden=true\n"), NOBODY),
    ("masked", Text("[Desktop Entry]\nHidden=true\n"), NOBODY),
    ("off", With("NoDisplay=true\n"), NOBODY),
    (
        "bare-off",
        Text("[Desktop Entry]\nNoDisplay=true\n"),
        NOBODY,
    ),
    ("loud", With("NoDisplay=TRUE\n"), NOBODY),
    ("not-off", With("NoDisplay=false\nHidden=no\n"), USERS),
    ("only", With("OnlyShowIn=GNOME;\n"), NOBODY),
    ("only-us", With("OnlyShowIn=GNOME;icedtea;\n"), USERS),
    ("not-us", With("NotShowIn=icedtea;\n"), NOBODY),
    ("not-them", With("NotShowIn=GNOME;\n"), USERS),
    (
        "gone",
        With("TryExec=icedtea-no-such-binary\n"),
        NOT_INSTALLED,
    ),
    (
        "gone-path",
        With("TryExec=/icedtea/no/such\n"),
        NOT_INSTALLED,
    ),
    ("there", With("TryExec=sh\n"), USERS),
    ("no-try", With("TryExec=\n"), USERS),
    // The first of two keys counts, and only those of the entry's own group.
    ("twice", With("Name=Second\nExec=false\n"), USERS),
    (
        "action",
        With("[Desktop Action X]\nName=Shadow\nHidden=true\n"),
        USERS,
    ),
    // A name the specification does not have, but apps do.
    ("Notepad++", With(""), USERS),
    ("My App", With(""), USERS),
    ("comment", With("\n# Hidden=true\n"), USERS),
    // Translations nobody here asked for.
    ("foreign", With("Name[xx]=Foreign\n"), USERS),
    // These say nothing, so the system's copy counts.
    ("nameless", Text("[Desktop Entry]\nExec=false\n"), SYSTEMS),
    (
        "empty-name",
        Text("[Desktop Entry]\nName=\nName=User\nExec=false\n"),
        SYSTEMS,
    ),
    ("no-exec", Text("[Desktop Entry]\nName=user\n"), SYSTEMS),
    (
        "no-group",
        Text("[Other]\nName=user\nExec=false\nHidden=true\n"),
        SYSTEMS,
    ),
    ("noise", Text("not a desktop file"), SYSTEMS),
    (
        "folder",
        Unreadable(|path| std::fs::create_dir(path).unwrap()),
        SYSTEMS,
    ),
    (
        "bytes",
        Unreadable(|path| {
            std::fs::write(path, b"[Desktop Entry]\nName=\xff\nHidden=true\n").unwrap()
        }),
        SYSTEMS,
    ),
    (
        "pipe",
        Unreadable(|path| {
            let made = std::process::Command::new("mkfifo").arg(path).status();
            assert!(made.unwrap().success());
        }),
        SYSTEMS,
    ),
    (
        "dangling",
        Unreadable(|path| symlink("/icedtea/no/such", path).unwrap()),
        SYSTEMS,
    ),
    // A link to a file that is the user's alone is as good as the file; one
    // that others can write is not read at all.
    ("link", Linked("", 0o644), USERS),
    ("link-off", Linked("Hidden=true\n", 0o600), NOBODY),
    ("link-group", Linked("", 0o664), USERS),
    ("link-open", Linked("", 0o646), SYSTEMS),
];

/// How large a file with this last line may be, and one byte more.
fn sized(exec: &str, size: u64) -> String {
    let start = format!("[Desktop Entry]\nName=user\nExec={exec}\n#");
    let end = "\nHidden=true\n";
    let filler = "x".repeat(size as usize - start.len() - end.len());
    format!("{start}{filler}{end}")
}

// Mutation check: change any rule of `icedtea_desktop_entry`'s `counting`,
// `read_entry`, `link_is_safe` or `visible_in`, or drop a policy's own check,
// and a case fails.
#[test]
fn everyone_makes_the_same_of_an_entry() {
    let root = tmpdir("entries");
    let [sys, user, elsewhere] = ["sys", "user", "elsewhere"].map(|name| {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).expect("dir");
        dir
    });
    let ran = |id: &str, whose: &str| root.join(format!("{id}.{whose}"));
    let exec = |id: &str, whose: &str| format!("touch \"{}\"", ran(id, whose).display());
    let full = |id: &str, whose: &str, keys: &str| {
        format!(
            "[Desktop Entry]\nName={whose}\nExec={}\n{keys}",
            exec(id, whose)
        )
    };
    let mut expected = Vec::new();
    for (id, copy, taken) in CASES {
        write_entry(&sys, id, &full(id, "sys", ""));
        let file = user.join(format!("{id}.desktop"));
        match copy {
            Text(text) => write_entry(&user, id, text),
            With(keys) => write_entry(&user, id, &full(id, "user", keys)),
            Unreadable(make) => make(&file),
            Linked(keys, mode) => {
                write_entry(&elsewhere, id, &full(id, "user", keys));
                let target = elsewhere.join(format!("{id}.desktop"));
                let mode = std::fs::Permissions::from_mode(*mode);
                std::fs::set_permissions(&target, mode).expect("chmod");
                symlink(target, file).expect("link");
            }
        }
        expected.push((*id, *taken));
    }
    // Read to its last line, which hides the app, or not at all.
    let limit = icedtea_icons::entry::MAX_ENTRY_BYTES;
    for (id, size, taken) in [("large", limit, NOBODY), ("oversized", limit + 1, SYSTEMS)] {
        write_entry(&sys, id, &full(id, "sys", ""));
        write_entry(&user, id, &sized(&exec(id, "user"), size));
        expected.push((id, taken));
    }

    let dirs = [user, sys];
    let menu = icedtea_shell::launcher::DesktopIndex::scan(&dirs);
    let registry = scan_applications(&dirs);
    let (tx, _rx) = crossbeam_channel::unbounded();
    let mut state = State::new(default_config(), tx);
    state.set_app_dirs(dirs.to_vec());
    for (id, [listed, launched, registered]) in &expected {
        let name = |entry: Option<&str>| entry.map(str::to_owned);
        let in_menu = menu.iter().find(|app| app.id == *id);
        assert_eq!(
            name(in_menu.map(|app| &*app.name)),
            name(*listed),
            "{id}: the menu"
        );
        let in_registry = registry.iter().find(|app| app.id == *id);
        assert_eq!(
            name(in_registry.map(|app| &*app.name)),
            name(*registered),
            "{id}: the registry"
        );
        assert_eq!(
            spawn_app(&mut state, id),
            launched.is_some(),
            "{id}: launched"
        );
        if let Some(app) = in_menu {
            assert_eq!(app.launchable(), launched.is_some(), "{id}: launchable");
        }
        if let Some(whose) = launched {
            wait_for(&ran(id, whose));
        }
    }
    assert_quiescent("nobody's other copy runs", || {
        expected.iter().all(|(id, [_, launched, _])| {
            ["user", "sys"]
                .into_iter()
                .all(|whose| ran(id, whose).exists() == (*launched == Some(whose)))
        })
    });
    let _ = std::fs::remove_dir_all(&root);
}
