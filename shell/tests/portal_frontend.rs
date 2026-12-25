//! The mode as other programs ask for it: from the real `xdg-desktop-portal`, which has to find
//! the shell by the files of `session/launch/portal` and the name of the desktop.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use icedtea_registry_schema::ColorScheme;
use icedtea_shell::apps::Apps;
use icedtea_shell::style::Look;
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedValue, Value};

const WAIT: Duration = Duration::from_secs(20);

/// It ends with the test.
struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The portal is no command: distributions have it in either of these.
fn frontend() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let usual = ["/usr/libexec", "/usr/lib"].map(PathBuf::from);
    let mut dirs = usual.into_iter().chain(std::env::split_paths(&path));
    dirs.find_map(|dir| Some(dir.join("xdg-desktop-portal")).filter(|file| file.is_file()))
}

// Mutation checks: another `Interfaces=` or `DBusName=` in `icedtea.portal`; the `Settings` line
// for another backend in `icedtea-portals.conf`; tell nobody of the look after connecting.
#[test]
fn the_real_portal_hears_of_the_mode_in_our_desktop_only() {
    let (Some(frontend), Some(bus)) = (frontend(), private_bus::spawn()) else {
        eprintln!(
            "{} no xdg-desktop-portal or dbus-daemon",
            private_bus::SKIP_MARKER
        );
        return;
    };
    private_bus::point_session_bus_at(&bus.address);
    let home = tempfile::tempdir().expect("a directory");
    let files = home.path().join("portals");
    std::fs::create_dir(&files).expect("a directory");
    let ours = Path::new(env!("CARGO_MANIFEST_DIR")).join("../session/launch/portal");
    for name in ["icedtea.portal", "icedtea-portals.conf"] {
        std::fs::copy(ours.join(name), files.join(name)).expect("it is ours");
    }
    // Another desktop's, which is there as well and comes first by its name.
    let gtk = "[portal]\nDBusName=org.icedtea.NotThere\n\
               Interfaces=org.freedesktop.impl.portal.Settings\nUseIn=gnome\n";
    std::fs::write(files.join("gtk.portal"), gtk).expect("a file");
    let start = |desktop: &str| {
        let mut portal = Command::new(&frontend);
        portal.arg("--replace");
        for dir in [
            "HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_RUNTIME_DIR",
        ] {
            portal.env(dir, home.path());
        }
        portal
            .env("XDG_DESKTOP_PORTAL_DIR", &files)
            .env("XDG_CURRENT_DESKTOP", desktop)
            .env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent")
            .env("GSETTINGS_BACKEND", "memory")
            .env("GIO_USE_VFS", "local");
        Killed(portal.spawn().expect("it starts"))
    };
    let client = Connection::session().expect("the bus");
    let settings = Proxy::new(
        &client,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Settings",
    )
    .expect("a proxy");
    let read = || -> zbus::Result<OwnedValue> {
        settings.call("ReadOne", &("org.freedesktop.appearance", "color-scheme"))
    };
    let owner = || {
        let bus = zbus::blocking::fdo::DBusProxy::new(&client).expect("a proxy");
        let name = settings.destination().clone();
        bus.get_name_owner(name).ok()
    };
    let wait_for = |what: &str, is_so: &dyn Fn() -> bool| {
        let begun = Instant::now();
        while !is_so() {
            assert!(begun.elapsed() < WAIT, "{what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };

    // It is there before the shell, as after a login.
    let first = start("icedtea");
    wait_for("the portal", &|| owner().is_some());
    let signals = settings.receive_signal("SettingChanged").expect("a match");
    let (tx, told) = mpsc::channel();
    std::thread::spawn(move || signals.for_each(|signal| drop(tx.send(signal))));
    let next = || loop {
        let signal = told.recv_timeout(WAIT).expect("a signal");
        let body = signal.body();
        let (_, key, value): (String, String, Value<'_>) =
            body.deserialize().expect("three things");
        if key == "color-scheme" {
            break value.try_to_owned().expect("no descriptor");
        }
    };
    let apps = Apps::start();
    for (scheme, says) in [(ColorScheme::Dark, 1_u32), (ColorScheme::Light, 2)] {
        apps.tell(&Look {
            scheme,
            ..Look::default()
        });
        assert_eq!(*next(), Value::from(says), "{scheme:?}");
        assert_eq!(*read().expect("an answer"), Value::from(says), "{scheme:?}");
    }
    drop(first);

    // Without the name of our desktop it does not know whom to ask.
    wait_for("the end of the portal", &|| owner().is_none());
    let _other = start("");
    wait_for("the other portal", &|| owner().is_some());
    assert!(read().is_err(), "{:?}", read());
}
