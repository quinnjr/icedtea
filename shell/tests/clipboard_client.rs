//! The panel's client of the clipboard, when the bus drops it.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::time::Duration;

use icedtea_contract::{CLIP_BUS_NAME, CLIP_PATH, ClipEntry};
use icedtea_shell::clip_client;
use icedtea_shell::clipboard::ClipUpdate;
use zbus::blocking::Connection;
use zbus::blocking::connection::Builder;

struct Fake;

#[zbus::interface(name = "org.icedtea.Clipboard")]
impl Fake {
    fn get_history(&self) -> Vec<ClipEntry> {
        Vec::new()
    }
}

fn clipboard(address: &str) -> Connection {
    Builder::address(address)
        .and_then(|builder| builder.serve_at(CLIP_PATH, Fake))
        .and_then(|builder| builder.name(CLIP_BUS_NAME))
        .and_then(Builder::build)
        .expect("a clipboard")
}

/// It has the history of the clipboard that is there after that, and hears of its changes. Once
/// the panel is gone it ends.
// Mutation checks: return when the bus drops it, or when it cannot be asked; go on without a
// panel.
#[test]
fn the_history_is_followed_again_after_the_bus_dropped_it() {
    const LONG: Duration = Duration::from_secs(20);
    let dir = tempfile::tempdir().expect("a directory");
    let socket = dir.path().join("bus");
    let Some(bus) = private_bus::spawn_at(&socket) else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    let address = bus.address.clone();
    let first = clipboard(&address);
    let (tx, updates) = async_channel::unbounded();
    let (ended, has_ended) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        clip_client::follow(&tx, Some(&address));
        let _ = ended.send(());
    });
    let changed = |clipboard: &Connection| {
        let to = None::<&str>;
        let sent = clipboard.emit_signal(to, CLIP_PATH, CLIP_BUS_NAME, "history_changed", &());
        sent.expect("emit");
    };
    let next = |clipboard: Option<&Connection>| {
        let start = std::time::Instant::now();
        while updates.is_empty() {
            assert!(start.elapsed() < LONG, "nothing came");
            if let Some(clipboard) = clipboard {
                changed(clipboard);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        while let Ok(ClipUpdate::History(_)) = updates.try_recv() {}
    };
    next(None);
    next(Some(&first));
    drop((first, bus));
    // It finds no bus, and then no clipboard.
    std::thread::sleep(Duration::from_millis(700));
    let bus = private_bus::spawn_at(&socket).expect("a bus");
    std::thread::sleep(Duration::from_millis(1200));
    let second = clipboard(&bus.address);
    next(None);
    next(Some(&second));

    updates.close();
    changed(&second);
    has_ended.recv_timeout(LONG).expect("it ends");
}
