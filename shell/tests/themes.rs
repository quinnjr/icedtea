//! What GTK programs are told of the themes that the user has chosen, while the shell follows the
//! registry.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_registry::{Registry, Store, Value, service};
use icedtea_registry_schema::{ColorScheme, appearance, themes};
use icedtea_shell::{apps, style};

const WAIT: Duration = Duration::from_secs(20);

/// Keeps a value for each key in a file beside it, and notes what it is asked for.
const GSETTINGS: &str = r#"#!/bin/sh
echo "$@" >> "$0.asked"
case $1 in
    get) cat "$0.$3";;
    set) printf '%s\n' "$4" > "$0.$3";;
    reset) echo reset > "$0.$3";;
esac
"#;

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().expect("in a dir")).expect("its dir");
    std::fs::write(path, text).expect("a file");
}

// Mutation checks: do not watch the themes; tell of the chosen theme in both modes; set what is
// not installed; leave what is not chosen any more, or reset what was never ours; reset what
// somebody else has set since.
#[test]
fn gtk_programs_have_the_themes_that_are_chosen() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    private_bus::point_session_bus_at(&bus.address);
    let dir = tempfile::tempdir().expect("a directory");
    let at = |path: &str| dir.path().join(path);
    let program = at("bin/gsettings");
    write(&program, GSETTINGS);
    let mode = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(&program, mode).expect("it can be run");
    let value_of = |key: &str| at(&format!("bin/gsettings.{key}"));
    for (key, value) in [
        ("gtk-theme", "'Adwaita'"),
        ("icon-theme", "'Theirs'"),
        ("cursor-theme", "'Theirs'"),
        ("cursor-size", "24"),
        ("font-name", "'Theirs 10'"),
    ] {
        write(&value_of(key), &format!("{value}\n"));
    }
    for theme in ["Arc", "Arc-Dark"] {
        write(&at(&format!("data/themes/{theme}/gtk-3.0/gtk.css")), "");
    }
    let index = "[Icon Theme]\nDirectories=a\n[a]\nSize=16\n";
    write(&at("data/icons/Pretty/index.theme"), index);
    write(&at("data/icons/Arrows/cursors/left_ptr"), "");
    let path = std::env::var("PATH").unwrap_or_default();
    // SAFETY: this is the only test of the program, and has no other thread yet.
    unsafe {
        std::env::set_var("PATH", format!("{}:{path}", at("bin").display()));
        std::env::set_var("HOME", dir.path());
        std::env::set_var("XDG_DATA_HOME", at("data"));
        std::env::set_var("XDG_DATA_DIRS", at("none"));
        std::env::set_var(apps::SETS_GSETTINGS, "1");
    }
    let store = Store::in_memory(icedtea_registry_schema::schema()).expect("a store");
    let (changes, changed) = crossbeam_channel::unbounded();
    let store = Arc::new(Mutex::new(store));
    let _daemon = service::spawn(store, changed, changes).expect("a daemon");
    style::follow_settings(|_| {});
    let registry = Registry::connect().expect("the registry");
    let set = |key: &str, value: Value| registry.set(key, &value).expect("set");
    let name = |name: &str| Value::Str(name.to_string());
    let scheme = |scheme: ColorScheme| set(appearance::COLOR_SCHEME, name(scheme.name()));
    let wait_for = |key: &str, wanted: &str| {
        let begun = Instant::now();
        loop {
            let is = std::fs::read_to_string(value_of(key)).unwrap_or_default();
            if is.trim() == wanted {
                return;
            }
            assert!(begun.elapsed() < WAIT, "{key} is {is}, not {wanted}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    // It is through with all before this once this is told, as it takes one after the other.
    let settle = |to: ColorScheme| {
        scheme(to);
        wait_for("color-scheme", &format!("prefer-{}", to.name()));
        let size = if to == ColorScheme::Dark { 12 } else { 13 };
        set(themes::FONT, name("Inter"));
        set(themes::FONT_SIZE, Value::Uint(size));
        wait_for("font-name", &format!("'Inter {size}'"));
    };

    // Nothing is chosen, and nothing touched but what goes by the mode.
    wait_for("gtk-theme", "Adwaita-dark");
    let asked = || std::fs::read_to_string(at("bin/gsettings.asked")).unwrap_or_default();
    for key in ["icon-theme", "cursor-", "font-name"] {
        assert!(!asked().contains(key), "{}", asked());
    }

    set(themes::GTK, name("Arc"));
    wait_for("gtk-theme", "'Arc-Dark'");
    scheme(ColorScheme::Light);
    wait_for("gtk-theme", "'Arc'");
    set(themes::ICONS, name("Pretty"));
    wait_for("icon-theme", "'Pretty'");
    set(themes::CURSOR, name("Arrows"));
    wait_for("cursor-theme", "'Arrows'");
    set(themes::CURSOR_SIZE, Value::Uint(48));
    wait_for("cursor-size", "48");
    settle(ColorScheme::Dark);

    // One that is not there is as good as none.
    std::fs::remove_dir_all(at("data/icons/Pretty")).expect("uninstalled");
    settle(ColorScheme::Light);
    wait_for("icon-theme", "reset");
    set(themes::GTK, name("../Arc"));
    wait_for("gtk-theme", "Adwaita");
    set(themes::ICONS, Value::Null);

    // What was ours is taken back, and what somebody has set since is not.
    write(&value_of("cursor-theme"), "'Theirs'\n");
    set(themes::CURSOR, Value::Null);
    set(themes::CURSOR_SIZE, Value::Null);
    wait_for("cursor-size", "reset");
    settle(ColorScheme::Dark);
    wait_for("cursor-theme", "'Theirs'");
    wait_for("gtk-theme", "Adwaita-dark");
    set(themes::FONT, Value::Null);
    wait_for("font-name", "reset");
}
