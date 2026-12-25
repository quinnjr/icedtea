//! What programs that are not ours are told of the mode, by the bus and by `gsettings`, while the
//! shell follows the registry.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use icedtea_registry::{Registry, Store, Value as Stored, service};
use icedtea_registry_schema::{ColorScheme, appearance};
use icedtea_shell::{apps, style};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedValue, Value};

const WAIT: Duration = Duration::from_secs(20);

/// Notes what it is asked for. The theme is what the file beside it says.
const GSETTINGS: &str = r#"#!/bin/sh
echo "$@" >> "$0.asked"
if [ "$1" = get ]; then cat "$0.theme"; fi
"#;

// Mutation checks: say 1 for light; leave out `tell` in `follow_settings`, or the signal; set the
// theme whatever it is.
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
    }
    let store = Store::in_memory(icedtea_registry_schema::schema()).expect("a store");
    let (changes, changed) = crossbeam_channel::unbounded();
    let store = Arc::new(Mutex::new(store));
    let _daemon = service::spawn(store, changed, changes).expect("a daemon");

    let (tx, looks) = mpsc::channel();
    style::on_change(move || tx.send(style::look()).is_ok());
    style::follow_settings();

    let client = Connection::session().expect("the bus");
    let interface = "org.freedesktop.impl.portal.Settings";
    let portal = Proxy::new(&client, apps::NAME, apps::PATH, interface).expect("a proxy");
    let read =
        |key: &str| portal.call::<_, _, OwnedValue>("Read", &("org.freedesktop.appearance", key));
    let begun = Instant::now();
    let scheme = loop {
        match read("color-scheme") {
            Ok(value) => break value,
            Err(err) => assert!(begun.elapsed() < WAIT, "{err}"),
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(*scheme, Value::from(1_u32), "dark");
    assert!(read("font").is_err());

    let incoming = portal.receive_signal("SettingChanged").expect("a match");
    let (tx, signals) = mpsc::channel();
    std::thread::spawn(move || incoming.for_each(|signal| drop(tx.send(signal))));
    let registry = Registry::connect().expect("the registry");
    let light = Stored::Str("light".to_string());
    registry.set(appearance::COLOR_SCHEME, &light).expect("set");
    let mut told = HashMap::new();
    for _ in 0..2 {
        let signal = signals.recv_timeout(WAIT).expect("a signal");
        let body = signal.body();
        let (namespace, key, value): (String, String, Value<'_>) =
            body.deserialize().expect("three things");
        assert_eq!(namespace, "org.freedesktop.appearance");
        told.insert(key, value.try_to_owned().expect("no descriptor"));
    }
    assert_eq!(*told["color-scheme"], Value::from(2_u32), "light");
    assert!(matches!(&*told["accent-color"], Value::Structure(it) if it.fields().len() == 3));

    type All = HashMap<String, HashMap<String, OwnedValue>>;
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

    let schema = "org.gnome.desktop.interface";
    let wanted = |scheme: &str, theme: &str| {
        [
            format!("set {schema} color-scheme {scheme}"),
            format!("get {schema} gtk-theme"),
            format!("set {schema} gtk-theme {theme}"),
        ]
    };
    let mut wanted = [
        wanted("prefer-dark", "Adwaita-dark"),
        wanted("prefer-light", "Adwaita"),
    ]
    .concat();
    let begun = Instant::now();
    let is_as_wanted = |wanted: &[String]| {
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
    assert!(is_as_wanted(&wanted), "{:?}", asked_for());

    // A theme that the user has chosen stays.
    std::fs::write(&theme, "'Other'\n").expect("a theme");
    let dark = Stored::Str("dark".to_string());
    registry.set(appearance::COLOR_SCHEME, &dark).expect("set");
    wanted.push(format!("set {schema} color-scheme prefer-dark"));
    wanted.push(format!("get {schema} gtk-theme"));
    assert!(is_as_wanted(&wanted), "{:?}", asked_for());
    std::thread::sleep(Duration::from_millis(200));
    assert!(is_as_wanted(&wanted), "{:?}", asked_for());
}
