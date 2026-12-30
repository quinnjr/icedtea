//! What programs that are not ours are told of the mode, by the bus and by `gsettings`, while the
//! shell follows the registry.

#[path = "support/portal.rs"]
mod portal;
#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use icedtea_bus::{Connection, Proxy};
use icedtea_registry::{Registry, Store, Value as Stored, service};
use icedtea_registry_schema::{ColorScheme, appearance};
use icedtea_shell::{apps, style};
use zbus::{OwnedVariant, Variant};

const WAIT: Duration = Duration::from_secs(20);

/// Notes what it is asked for. The theme is what the file beside it says.
const GSETTINGS: &str = r#"#!/bin/sh
echo "$@" >> "$0.asked"
if [ -e "$0.hangs" ]; then exec sleep 1000; fi
if [ -e "$0.fails" ]; then exit 1; fi
case "$1 $3" in
"get button-layout") echo "'appmenu:close'" ;;
get*) cat "$0.theme" ;;
esac
"#;

// Mutation checks: say 1 for light; leave out `tell` in `follow_settings`, or the signal; set the
// theme whatever it is; tell of the look each time anything changes; wait for `gsettings` for
// ever; have the thread that follows the registry wait for it; set the buttons each time; do not
// tell the terminals, or leave the home as it is.
#[test]
fn other_programs_are_told_of_the_mode() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    private_bus::point_session_bus_at(&bus.address);
    let dir = tempfile::tempdir().expect("a directory");
    let program = dir.path().join("gsettings");
    std::fs::write(&program, GSETTINGS).expect("a program");
    let mode = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(&program, mode).expect("it can be run");
    let asked = dir.path().join("gsettings.asked");
    let theme = dir.path().join("gsettings.theme");
    std::fs::write(&theme, "'Adwaita'\n").expect("a theme");
    let path = std::env::var("PATH").unwrap_or_default();
    // SAFETY: this is the only test of the program, and has no other thread yet.
    unsafe {
        std::env::set_var("PATH", format!("{}:{path}", dir.path().display()));
        std::env::set_var(apps::SETS_GSETTINGS, "1");
        std::env::set_var("XDG_STATE_HOME", dir.path());
        // What terminals read is in there, and is not to be that of whoever runs this.
        std::env::set_var("HOME", dir.path());
    }
    let store = Store::in_memory(icedtea_registry_schema::schema()).expect("a store");
    let (changes, changed) = crossbeam_channel::unbounded();
    let store = Arc::new(Mutex::new(store));
    let _daemon = service::spawn(store, changed, changes).expect("a daemon");

    let (tx, looks) = mpsc::channel();
    let _listening = style::on_change(move || drop(tx.send(style::look())));
    let client = Connection::session().expect("the bus");
    let interface = "org.freedesktop.impl.portal.Settings";
    let portal = Proxy::new(&client, apps::NAME, apps::PATH, interface).expect("a proxy");
    // Before there is anybody to tell: what the shell says first is not to be taken for news.
    let signals = portal::Told::by(&client, apps::NAME, interface);
    let (height_tx, heights) = mpsc::channel();
    style::follow_settings(move |all| {
        let _ = height_tx.send(all.bar_height);
    });

    let two = || {
        let two = [signals.next(), signals.next()];
        HashMap::from(two.map(|(namespace, key, value)| {
            assert_eq!(namespace, "org.freedesktop.appearance");
            (key, value)
        }))
    };
    assert_eq!(*two()["color-scheme"], Variant::from(1_u32), "dark");
    let read =
        |key: &str| portal.call::<_, _, OwnedVariant>("Read", &("org.freedesktop.appearance", key));
    let scheme = read("color-scheme").expect("an answer");
    assert_eq!(*scheme, Variant::from(1_u32), "dark");
    assert!(read("font").is_err());

    let schema = "org.gnome.desktop.interface";
    let wanted = |scheme: &str, theme: &str| {
        [
            format!("set {schema} color-scheme {scheme}"),
            format!("get {schema} gtk-theme"),
            format!("set {schema} gtk-theme {theme}"),
        ]
    };
    let is_as_wanted = |wanted: &[String]| {
        let begun = Instant::now();
        while begun.elapsed() < WAIT {
            let asked = std::fs::read_to_string(&asked).unwrap_or_default();
            if asked.lines().eq(wanted) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    };
    let asked_for = || std::fs::read_to_string(&asked);
    // Or it may go by the last of the two only.
    // The buttons of their title bars are ours once and for all.
    let buttons = "org.gnome.desktop.wm.preferences button-layout";
    let buttons = [
        format!("get {buttons}"),
        // What there would be by itself.
        format!("get {buttons}"),
        format!("set {buttons} ':minimize,maximize,close'"),
    ];
    let dark = [&wanted("prefer-dark", "'Adwaita-dark'")[..], &buttons].concat();
    assert!(is_as_wanted(&dark), "{:?}", asked_for());

    let registry = Registry::connect().expect("the registry");
    let light = Stored::Str("light".to_string());
    registry.set(appearance::COLOR_SCHEME, &light).expect("set");
    let told = two();
    assert_eq!(*told["color-scheme"], Variant::from(2_u32), "light");
    let accent = &told["accent-color"];
    assert_eq!(accent.value_signature().to_string(), "(ddd)");

    type All = HashMap<String, HashMap<String, OwnedVariant>>;
    for (names, is_there) in [
        (vec![], true),
        (vec!["org.freedesktop.*"], true),
        (vec!["org.gnome.*", "org.freedesktop.appearance"], true),
        (vec!["org.gnome.*"], false),
    ] {
        let all: All = portal.call("ReadAll", &(names.clone(),)).expect("all");
        let ours = all.get("org.freedesktop.appearance");
        assert_eq!(ours == Some(&told), is_there, "{names:?}: {all:?}");
    }

    // The shell itself had it before the others.
    let last = looks.try_iter().last().expect("a look");
    assert_eq!(last.scheme, ColorScheme::Light);

    let mut wanted = [&dark[..], &wanted("prefer-light", "'Adwaita'")].concat();
    assert!(is_as_wanted(&wanted), "{:?}", asked_for());

    // A theme that the user has chosen stays.
    std::fs::write(&theme, "'Other'\n").expect("a theme");
    let dark = Stored::Str("dark".to_string());
    registry.set(appearance::COLOR_SCHEME, &dark).expect("set");
    wanted.push(format!("set {schema} color-scheme prefer-dark"));
    wanted.push(format!("get {schema} gtk-theme"));
    assert!(is_as_wanted(&wanted), "{:?}", asked_for());

    // What does not change the look is not told, and nothing is set again.
    let height = icedtea_registry_schema::appearance::BAR_HEIGHT;
    registry.set(height, &Stored::Uint(50)).expect("set");
    while heights
        .recv_timeout(Duration::from_secs(20))
        .expect("whoever goes by it is")
        != 50
    {}
    std::thread::sleep(Duration::from_millis(500));
    assert!(is_as_wanted(&wanted), "{:?}", asked_for());

    // One that does not end holds up nothing here, and is ended; then only the last wish counts.
    let hangs = dir.path().join("gsettings.hangs");
    std::fs::write(&hangs, "").expect("a file");
    let begun = Instant::now();
    looks.try_iter().for_each(drop);
    for (mode, scheme) in [
        (&light, ColorScheme::Light),
        (&dark, ColorScheme::Dark),
        (&light, ColorScheme::Light),
        (&dark, ColorScheme::Dark),
        (&light, ColorScheme::Light),
    ] {
        registry.set(appearance::COLOR_SCHEME, mode).expect("set");
        let look = looks.recv_timeout(WAIT).expect("a look");
        assert_eq!(look.scheme, scheme);
    }
    assert!(begun.elapsed() < Duration::from_secs(5), "it waited");
    wanted.push(format!("set {schema} color-scheme prefer-light"));
    assert!(is_as_wanted(&wanted), "{:?}", asked_for());
    std::fs::remove_file(&hangs).expect("it goes on");
    wanted.push(format!("set {schema} color-scheme prefer-light"));
    wanted.push(format!("get {schema} gtk-theme"));
    assert!(is_as_wanted(&wanted), "{:?}", asked_for());

    // One that cannot is not asked again each time that anything is set.
    std::fs::write(dir.path().join("gsettings.fails"), "").expect("a file");
    registry.set(appearance::COLOR_SCHEME, &dark).expect("set");
    wanted.push(format!("set {schema} color-scheme prefer-dark"));
    assert!(is_as_wanted(&wanted), "{:?}", asked_for());
    registry.set(height, &Stored::Uint(48)).expect("set");
    std::thread::sleep(Duration::from_millis(500));
    assert!(is_as_wanted(&wanted), "{:?}", asked_for());
    // The terminals have heard of the last one as well, in this home. A process does not end while a
    // thread waits for the disk to have a file: with that of a real home it can take minutes.
    let foot = dir.path().join(".local/state/icedtea/foot.ini");
    let is_dark = || {
        let said = std::fs::read_to_string(&foot);
        said.is_ok_and(|said| said.lines().any(|line| line == "initial-color-theme=dark"))
    };
    let begun = Instant::now();
    while !is_dark() {
        assert!(
            begun.elapsed() < WAIT,
            "{:?}",
            std::fs::read_to_string(&foot)
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let me = std::process::id().to_string();
    let left = || -> Vec<String> {
        let all = std::fs::read_dir("/proc").expect("proc").flatten();
        let mine = all.filter_map(|entry| {
            let stat = std::fs::read_to_string(entry.path().join("stat")).ok()?;
            let (name, rest) = stat.rsplit_once(')')?;
            let is_mine = rest.split_whitespace().nth(1) == Some(&*me);
            (is_mine && !name.contains("dbus-daemon")).then(|| name.to_string())
        });
        mine.collect()
    };
    let begun = Instant::now();
    while !left().is_empty() {
        assert!(begun.elapsed() < WAIT, "not waited for: {:?}", left());
        std::thread::sleep(Duration::from_millis(20));
    }
}
