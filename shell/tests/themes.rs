//! What GTK programs are told of the themes that the user has chosen, while the shell follows the
//! registry.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_registry::{Registry, Store, Value, service};
use icedtea_registry_schema::{ColorScheme, Themes, appearance, themes};
use icedtea_shell::style::Look;
use icedtea_shell::{apps, style};

const WAIT: Duration = Duration::from_secs(20);

/// Keeps a value for each key in a file beside it, and notes what it is asked for. With the
/// backend that has nothing in it, all is as in the schema.
const GSETTINGS: &str = r#"#!/bin/sh
if [ "$GSETTINGS_BACKEND" = memory ]; then
    case $3 in
        gtk-theme) echo "'Adwaita'";;
        cursor-size) echo 24;;
        *) echo "'Usual'";;
    esac
    exit
fi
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

/// A home with some themes, and a `gsettings` of its own with what the user has set by themselves.
struct Home(tempfile::TempDir);

impl Home {
    fn new() -> Home {
        let home = Home(tempfile::tempdir().expect("a directory"));
        let program = home.at("bin/gsettings");
        write(&program, GSETTINGS);
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(&program, mode).expect("it can be run");
        for (key, value) in [
            ("gtk-theme", "'Adwaita'"),
            ("icon-theme", "'Theirs'"),
            ("cursor-theme", "'Usual'"),
            ("cursor-size", "24"),
            ("font-name", "'Theirs 10'"),
            ("button-layout", "'close:'"),
        ] {
            write(&home.value_of(key), &format!("{value}\n"));
        }
        for theme in ["Arc", "Arc-Dark"] {
            write(
                &home.at(&format!("data/themes/{theme}/gtk-3.0/gtk.css")),
                "",
            );
        }
        home.install_icons();
        write(&home.at("data/icons/Arrows/cursors/left_ptr"), "");
        let path = std::env::var("PATH").unwrap_or_default();
        // SAFETY: each test has a process of its own, and this one no other thread yet.
        unsafe {
            std::env::set_var("PATH", format!("{}:{path}", home.at("bin").display()));
            std::env::set_var("HOME", home.0.path());
            std::env::set_var("XDG_DATA_HOME", home.at("data"));
            std::env::set_var("XDG_DATA_DIRS", home.at("none"));
            std::env::remove_var("XDG_STATE_HOME");
            std::env::remove_var("XCURSOR_PATH");
            std::env::remove_var("GSETTINGS_BACKEND");
            std::env::set_var(apps::SETS_GSETTINGS, "1");
        }
        home
    }

    fn at(&self, path: &str) -> PathBuf {
        self.0.path().join(path)
    }

    fn value_of(&self, key: &str) -> PathBuf {
        self.at(&format!("bin/gsettings.{key}"))
    }

    fn install_icons(&self) {
        let index = "[Icon Theme]\nDirectories=a\n[a]\nSize=16\n";
        write(&self.at("data/icons/Pretty/index.theme"), index);
    }

    fn wait_for(&self, key: &str, wanted: &str) {
        let begun = Instant::now();
        loop {
            let is = std::fs::read_to_string(self.value_of(key)).unwrap_or_default();
            if is.trim() == wanted {
                return;
            }
            assert!(begun.elapsed() < WAIT, "{key} is {is}, not {wanted}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Another shell, which is through with all once this is.
    fn start_again(&self, scheme: ColorScheme) {
        write(&self.value_of("color-scheme"), "");
        let apps = apps::Apps::start();
        let look = |scheme| Look {
            scheme,
            ..Look::default()
        };
        // It is through with the first once it is told of the next.
        let other = match scheme {
            ColorScheme::Dark => ColorScheme::Light,
            ColorScheme::Light => ColorScheme::Dark,
        };
        for scheme in [other, scheme] {
            apps.tell(&look(scheme), &Themes::default());
            self.wait_for("color-scheme", &format!("prefer-{}", scheme.name()));
        }
    }
}

// Mutation checks: do not watch the themes; tell of the chosen theme in both modes; set what is
// not installed; leave what is not chosen any more, or reset what was never ours; reset what
// somebody else has set since; reset what the user had; do not look at what is installed later;
// set the buttons whatever they are.
#[test]
fn gtk_programs_have_the_themes_that_are_chosen() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    private_bus::point_session_bus_at(&bus.address);
    let home = Home::new();
    let at = |path: &str| home.at(path);
    let value_of = |key: &str| home.value_of(key);
    let wait_for = |key: &str, wanted: &str| home.wait_for(key, wanted);
    let store = Store::in_memory(icedtea_registry_schema::schema()).expect("a store");
    let (changes, changed) = crossbeam_channel::unbounded();
    let store = Arc::new(Mutex::new(store));
    let _daemon = service::spawn(store, changed, changes).expect("a daemon");
    style::follow_settings(|_| {});
    let registry = Registry::connect().expect("the registry");
    let set = |key: &str, value: Value| registry.set(key, &value).expect("set");
    let name = |name: &str| Value::Str(name.to_string());
    let scheme = |scheme: ColorScheme| set(appearance::COLOR_SCHEME, name(scheme.name()));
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
    wait_for("gtk-theme", "'Adwaita-dark'");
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
    scheme(ColorScheme::Light);
    wait_for("gtk-theme", "'Arc'");
    let chosen = std::fs::read_to_string(value_of("button-layout")).expect("a value");
    assert_eq!(chosen.trim(), "'close:'", "the user has chosen those");
    settle(ColorScheme::Dark);

    // One that is not there is as good as none, and is back once it is.
    std::fs::remove_dir_all(at("data/icons/Pretty")).expect("uninstalled");
    wait_for("icon-theme", "'Theirs'");
    home.install_icons();
    wait_for("icon-theme", "'Pretty'");
    set(themes::GTK, name("../Arc"));
    wait_for("gtk-theme", "'Adwaita-dark'");
    set(themes::ICONS, Value::Null);
    wait_for("icon-theme", "'Theirs'");

    // What was ours is taken back, and what somebody has set since is not.
    write(&value_of("cursor-theme"), "'Another'\n");
    set(themes::CURSOR, Value::Null);
    set(themes::CURSOR_SIZE, Value::Null);
    wait_for("cursor-size", "reset");
    settle(ColorScheme::Light);
    wait_for("cursor-theme", "'Another'");
    wait_for("gtk-theme", "'Adwaita'");
    set(themes::FONT, Value::Null);
    wait_for("font-name", "'Theirs 10'");
}

/// The user's own values outlive the shell: a choice may be taken back while it is not there.
// Mutation checks: keep them in memory alone; keep what is ours as what they had; leave out the
// values from between two choices; give a theme of theirs up for the mode's; take a chosen
// Adwaita for no choice.
#[test]
fn what_the_user_had_is_back_after_a_choice() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    private_bus::point_session_bus_at(&bus.address);
    let home = Home::new();
    write(&home.value_of("gtk-theme"), "'Own'\n");
    let mut size = 40;
    let mut tell = |gtk: Option<&str>, icons: Option<&str>, scheme: ColorScheme| {
        size += 1;
        let look = Look {
            scheme,
            ..Look::default()
        };
        let themes = Themes {
            gtk: gtk.map(str::to_owned),
            icons: icons.map(str::to_owned),
            ..Themes::default()
        };
        // Each is another shell.
        let apps = apps::Apps::start();
        apps.tell(&look, &themes);
        // It is the last to be set, and another for each, so that each is through before the next.
        let seen = Themes {
            cursor_size: Some(size),
            ..themes
        };
        apps.tell(&look, &seen);
        home.wait_for("cursor-size", &size.to_string());
        apps
    };
    let is = |key: &str, wanted: &str| home.wait_for(key, wanted);
    let _first = tell(None, None, ColorScheme::Light);
    is("gtk-theme", "'Own'");
    let _second = tell(Some("Arc"), Some("Pretty"), ColorScheme::Light);
    is("gtk-theme", "'Arc'");
    is("icon-theme", "'Pretty'");
    // Another program sets this one, and then there is a choice again.
    write(&home.value_of("icon-theme"), "'Newer'\n");
    let _third = tell(Some("Arc"), Some("Pretty"), ColorScheme::Dark);
    is("gtk-theme", "'Arc-Dark'");
    is("icon-theme", "'Pretty'");
    // GTK's own theme can be chosen over theirs, and goes with the mode.
    let _fourth = tell(Some("Adwaita"), Some("Pretty"), ColorScheme::Light);
    is("gtk-theme", "'Adwaita'");
    let _fifth = tell(Some("Adwaita"), Some("Pretty"), ColorScheme::Dark);
    is("gtk-theme", "'Adwaita-dark'");
    let _last = tell(None, None, ColorScheme::Dark);
    is("gtk-theme", "'Own'");
    is("icon-theme", "'Newer'");
}

/// What was kept is good though some of it is not text. Where it cannot be read at all, programs
/// still go by the mode, and nothing is set of which the user's own value may be in there.
// Mutation checks: take a file that is no text for none, or for an error; take one that cannot be
// read for none; do nothing more after what cannot be done; leave the theme of GTK as it is.
#[test]
fn what_was_kept_is_not_lost_for_a_file_that_is_damaged() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    private_bus::point_session_bus_at(&bus.address);
    let home = Home::new();
    let kept = home.at(".local/state/icedtea/gsettings");
    write(&kept, "");
    let tell = |apps: &apps::Apps, icons: Option<&str>, scheme: ColorScheme| {
        let look = Look {
            scheme,
            ..Look::default()
        };
        let themes = Themes {
            icons: icons.map(str::to_owned),
            gtk: icons.map(|_| "Arc".to_owned()),
            ..Themes::default()
        };
        apps.tell(&look, &themes);
        home.wait_for("color-scheme", &format!("prefer-{}", scheme.name()));
    };
    let is = |key: &str, wanted: &str| home.wait_for(key, wanted);

    write(&home.value_of("icon-theme"), "'Pretty'\n");
    let text = b"font-name\t'\xff'\t'Inter 11'\nicon-theme\t'Theirs'\t'Pretty'\n";
    std::fs::write(&kept, text).expect("a file");
    let first = apps::Apps::start();
    tell(&first, None, ColorScheme::Light);
    is("icon-theme", "'Theirs'");
    // Nothing is ours any more, which it writes last, with the buttons that they have.
    let begun = Instant::now();
    while std::fs::read(&kept).expect("a file") != b"button-layout\t'close:'\t'close:'\n" {
        assert!(begun.elapsed() < WAIT, "it is still kept");
        std::thread::sleep(Duration::from_millis(20));
    }

    std::fs::remove_file(&kept).expect("it is there");
    // It cannot be read, but it could be written over.
    std::os::unix::fs::symlink("gsettings", &kept).expect("a link");
    let second = apps::Apps::start();
    tell(&second, Some("Pretty"), ColorScheme::Dark);
    is("gtk-theme", "'Adwaita-dark'");
    // By then it is through with that.
    tell(&second, Some("Pretty"), ColorScheme::Light);
    is("gtk-theme", "'Adwaita'");
    is("icon-theme", "'Theirs'");
    let asked = std::fs::read_to_string(home.at("bin/gsettings.asked")).expect("it was asked");
    assert!(!asked.contains("icon-theme 'Pretty'"), "{asked}");

    let link = std::fs::read_link(&kept).expect("it is left alone");
    assert_eq!(link, Path::new("gsettings"));
    std::fs::remove_file(&kept).expect("it is there");
    tell(&second, Some("Pretty"), ColorScheme::Dark);
    is("gtk-theme", "'Arc-Dark'");
    is("icon-theme", "'Pretty'");
    tell(&second, None, ColorScheme::Light);
    is("icon-theme", "'Theirs'");
    is("gtk-theme", "'Adwaita'");
}

/// Programs get our buttons once, also if the shell starts again and again. A user who then has the
/// usual ones wants those.
// Mutation checks: set them at each start; do not keep that it is done; keep nothing of what there
// was; set them in the schema of the others; take what may not have been done for done.
#[test]
fn the_buttons_of_other_title_bars_are_set_once() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    private_bus::point_session_bus_at(&bus.address);
    let home = Home::new();
    let usual = "'appmenu:close'";
    let buttons = home.value_of("button-layout");
    write(&buttons, &format!("{usual}\n"));
    let start = |scheme: ColorScheme| home.start_again(scheme);
    start(ColorScheme::Dark);
    home.wait_for("button-layout", "':minimize,maximize,close'");
    let kept = std::fs::read_to_string(home.at(".local/state/icedtea/gsettings"));
    let kept = kept.expect("it is kept");
    let wanted = format!("button-layout\t{usual}\t':minimize,maximize,close'\n");
    assert_eq!(kept, wanted);
    let asked = std::fs::read_to_string(home.at("bin/gsettings.asked")).expect("it was asked");
    let set = "set org.gnome.desktop.wm.preferences button-layout ':minimize,maximize,close'";
    assert!(asked.lines().any(|line| line == set), "{asked}");

    start(ColorScheme::Light);
    write(&buttons, &format!("{usual}\n"));
    start(ColorScheme::Dark);
    let now = std::fs::read_to_string(&buttons).expect("a value");
    assert_eq!(now.trim(), usual);

    // It was not done with that before: it may have ended in between.
    let file = home.at(".local/state/icedtea/gsettings");
    write(
        &file,
        &format!("button-layout\t\t':minimize,maximize,close'\t{usual}\n"),
    );
    start(ColorScheme::Light);
    home.wait_for("button-layout", "':minimize,maximize,close'");
}

/// Who had buttons of their own at the first start has chosen the usual ones if those are there
/// later. Also if theirs were what ours have been once.
// Mutation checks: keep no record of theirs; keep it without what they had.
#[test]
fn the_usual_buttons_after_own_ones_are_chosen() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    private_bus::point_session_bus_at(&bus.address);
    let home = Home::new();
    let buttons = home.value_of("button-layout");
    for own in ["'close:'", "':maximize,close'"] {
        let _ = std::fs::remove_file(home.at(".local/state/icedtea/gsettings"));
        for there in [own, own, "'appmenu:close'", "'appmenu:close'"] {
            write(&buttons, &format!("{there}\n"));
            home.start_again(ColorScheme::Dark);
            let now = std::fs::read_to_string(&buttons).expect("a value");
            assert_eq!(now.trim(), there, "after {own}");
        }
    }
    let asked = std::fs::read_to_string(home.at("bin/gsettings.asked")).expect("it was asked");
    let asks = asked.matches("button-layout").count();
    assert_eq!(asks, 2, "once for each: {asked}");
}
