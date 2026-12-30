//! Files on their way from the window to the compositor, which something else stands in for here.

#[path = "../../session/tests/support/mod.rs"]
mod bus;
mod support;

use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use icedtea_contract::{COMPOSITOR_BUS_NAME, COMPOSITOR_PATH, Expiry, OpenOutcome};
use icedtea_harness::Compositor;
use icedtea_registry_schema::ColorScheme;
use support::{Files, LEFT, until};

const LONG: Duration = Duration::from_secs(60);
/// For something to come that must not.
const PAUSE: Duration = Duration::from_millis(700);
const KEY_ESC: u32 = 1;
const KEY_ENTER: u32 = 28;

type Call = (String, Vec<String>);

struct Starts(Sender<Call>);

#[zbus::interface(name = "org.icedtea.Compositor")]
impl Starts {
    fn open_with(&self, app_id: String, addresses: Vec<String>, until: Expiry) -> (u8, u32) {
        assert!(until.left().is_some());
        let _ = self.0.send((app_id, addresses));
        (OpenOutcome::Started as u8, 1)
    }
}

fn serve(address: &str) -> (icedtea_bus::Connection, Receiver<Call>) {
    let (tx, calls) = channel();
    let bus = zbus::connection::Builder::address(address);
    let bus = bus.serve_at(COMPOSITOR_PATH, Starts(tx));
    let bus = bus.name(COMPOSITOR_BUS_NAME);
    let bus = icedtea_bus::connect(bus).expect("a connection");
    (bus, calls)
}

/// A text goes to the editor at once. A program for Windows goes to its program once the user
/// agrees, and not by the Return that has opened it, or by Escape. What nothing opens says so.
// Mutation checks: leave the question out; have the keyboard at the button that agrees; do not have
// it back at the items.
#[test]
fn files_open_with_their_programs() {
    let Some(bus) = bus::spawn() else {
        eprintln!("{} no dbus-daemon", bus::SKIP_MARKER);
        return;
    };
    let (_served, calls) = serve(&bus.address);
    let compositor = Compositor::spawn();
    let scheme = ColorScheme::Dark;
    let mut files = Files::start_on(&bus.address, &compositor, scheme, true, |home| {
        let write = |path: &str, text: &[u8]| {
            let path = home.join(path);
            std::fs::create_dir_all(path.parent().expect("a folder")).expect("made");
            std::fs::write(path, text).expect("written");
        };
        write("a.txt", b"text");
        write("odd.bin", b"\0\x01");
        write("setup.exe", b"MZ");
        write(
            "../mime/globs2",
            b"50:text/plain:*.txt\n50:application/x-test-exe:*.exe\n",
        );
        for (id, of) in [
            ("edit", "Categories=TextEditor;\nMimeType=text/plain;"),
            (
                "windows",
                "NoDisplay=true\nMimeType=application/x-test-exe;",
            ),
        ] {
            let entry =
                format!("[Desktop Entry]\nType=Application\nName={id}\nExec=true %f\n{of}\n");
            write(&format!("../applications/{id}.desktop"), entry.as_bytes());
        }
    });
    let address = |name: &str| icedtea_files::single::address_of(&files.home().join(name));
    let (note, setup) = (address("a.txt"), address("setup.exe"));
    let next = || calls.recv_timeout(LONG).expect("it is opened");

    files.click("item a.txt", LEFT, 2);
    assert_eq!(next(), ("edit".to_owned(), vec![note.clone()]));

    files.click("item odd.bin", LEFT, 2);
    files.wait_for("notice");
    // It stays where it is, or the second click would be on another.
    files.click("item a.txt", LEFT, 2);
    assert_eq!(next(), ("edit".to_owned(), vec![note.clone()]));
    files.click("item odd.bin", LEFT, 2);
    files.wait_for("notice");

    files.click("item setup.exe", LEFT, 1);
    std::thread::sleep(PAUSE);
    files.keyboard.key_press(KEY_ENTER);
    files.wait_for("agree");
    std::thread::sleep(PAUSE);
    let is_gone = |files: &Files| {
        until("no question", || {
            files.place("agree").is_none().then_some(())
        });
    };
    // The keyboard is at "Cancel".
    files.keyboard.key_press(KEY_ENTER);
    is_gone(&files);
    std::thread::sleep(PAUSE);
    // And then back at the item.
    files.keyboard.key_press(KEY_ENTER);
    files.wait_for("agree");
    std::thread::sleep(PAUSE);
    files.keyboard.key_press(KEY_ESC);
    is_gone(&files);
    assert!(calls.recv_timeout(PAUSE).is_err(), "nobody agreed");
    files.click("item setup.exe", LEFT, 2);
    files.click("agree", LEFT, 1);
    assert_eq!(next(), ("windows".to_owned(), vec![setup]));
    is_gone(&files);
    assert!(calls.recv_timeout(PAUSE).is_err(), "once");
}
