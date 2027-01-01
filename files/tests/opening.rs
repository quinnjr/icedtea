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
/// Longer than the question has to be there before it is answered.
const READ: Duration = Duration::from_millis(1300);
/// For the menu, and for the items in another order.
const SHORT: Duration = Duration::from_millis(500);
const KEY_ESC: u32 = 1;
const KEY_1: u32 = 2;
const KEY_ENTER: u32 = 28;
const KEY_CTRL: u32 = 29;
const KEY_HOME: u32 = 102;
const KEY_RIGHT: u32 = 106;
const KEY_END: u32 = 107;
const KEY_DOWN: u32 = 108;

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
        for at in 0..40 {
            write(&format!("z{at:02}"), b"");
        }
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
    // It goes on from there, and what it comes to comes into view.
    for (key, item) in [(KEY_END, "item z39"), (KEY_HOME, "item a.txt")] {
        files.keyboard.key_press(key);
        until(item, || {
            let [_, y, _, h] = files.place(item)?;
            let [_, top, _, height] = files.place("scroller")?;
            (y >= top - 1.0 && y + h <= top + height + 1.0).then_some(())
        });
    }
    files.click("item setup.exe", LEFT, 2);
    files.wait_for("agree");
    std::thread::sleep(READ);
    files.click("agree", LEFT, 1);
    assert_eq!(next(), ("windows".to_owned(), vec![setup]));
    is_gone(&files);
    assert!(calls.recv_timeout(PAUSE).is_err(), "once");

    // One press of Return opens once, however long it is held.
    files.click("item a.txt", LEFT, 1);
    std::thread::sleep(PAUSE);
    files.keyboard.key_down(KEY_ENTER);
    assert_eq!(next(), ("edit".to_owned(), vec![note]));
    let held = calls.recv_timeout(READ);
    files.keyboard.key_up(KEY_ENTER);
    assert!(held.is_err(), "it opens again and again");
}

/// The question comes up under a pointer that has just clicked twice, and is not answered by the
/// clicks that go on there. It is once the user has had the time to read it.
// Mutation checks: have the button work at once; do not begin anew with a click that is too early.
#[test]
fn clicks_that_go_on_answer_nothing() {
    let Some(bus) = bus::spawn() else {
        eprintln!("{} no dbus-daemon", bus::SKIP_MARKER);
        return;
    };
    let (_served, calls) = serve(&bus.address);
    let compositor = Compositor::spawn();
    let scheme = ColorScheme::Light;
    let mut files = Files::start_on(&bus.address, &compositor, scheme, true, |home| {
        for folder in ["A", "B", "C"] {
            std::fs::create_dir(home.join(folder)).expect("made");
        }
        // The fourth tile here, and the first row there.
        for path in ["setup.exe", "A/setup.exe"] {
            std::fs::write(home.join(path), b"MZ").expect("written");
        }
        let data = home.parent().expect("a folder");
        for folder in ["mime", "applications"] {
            std::fs::create_dir(data.join(folder)).expect("made");
        }
        std::fs::write(
            data.join("mime/globs2"),
            "50:application/x-test-exe:*.exe\n",
        )
        .expect("written");
        let entry = "[Desktop Entry]\nType=Application\nName=Wine\nExec=true %f\n\
                     MimeType=application/x-test-exe;\n";
        std::fs::write(data.join("applications/windows.desktop"), entry).expect("written");
    });
    for is_table in [false, true] {
        if is_table {
            files.click("item A", LEFT, 2);
            until("the folder", || {
                files.place("item B").is_none().then_some(())
            });
            files.click("as_details", LEFT, 1);
            files.wait_for("heads");
        }
        let [x, y, w, h] = files.wait_for("item setup.exe");
        // Where the button will be: at the right end of the first line.
        let at = match is_table {
            true => (x + w - 60.0, y + h / 2.0),
            false => (x + w / 2.0, y + h / 2.0),
        };
        files.click_at(at, LEFT, 2);
        let [bx, by, bw, bh] = files.wait_for("agree");
        let is_under = (bx..bx + bw).contains(&at.0) && (by..by + bh).contains(&at.1);
        assert!(
            is_under,
            "{is_table}: {at:?} is not on it, and this says nothing"
        );
        // One more is a usual slip. Together they take longer than one wait.
        for _ in 0..4 {
            std::thread::sleep(Duration::from_millis(400));
            files.press(LEFT);
        }
        assert!(
            calls.recv_timeout(PAUSE).is_err(),
            "{is_table}: nobody has read it"
        );
        assert!(
            files.place("agree").is_some(),
            "{is_table}: it is still asked"
        );
        std::thread::sleep(READ);
        files.press(LEFT);
        let (program, opened) = calls.recv_timeout(LONG).expect("it is opened");
        assert_eq!((&*program, opened.len()), ("windows", 1));
        until("no question", || {
            files.place("agree").is_none().then_some(())
        });
    }
}

/// What is highlighted stays so in another order, which the menu of it asks for, and Return opens
/// that. An arrow goes on from where it is by then.
// Mutation checks: know the items of a flow by their place; go by the place of the focus.
#[test]
fn return_opens_the_same_file_in_another_order() {
    let Some(bus) = bus::spawn() else {
        eprintln!("{} no dbus-daemon", bus::SKIP_MARKER);
        return;
    };
    let (_served, calls) = serve(&bus.address);
    let compositor = Compositor::spawn();
    let scheme = ColorScheme::Dark;
    let mut files = Files::start_on(&bus.address, &compositor, scheme, true, |home| {
        // The largest first: f1 f4 f2 f3 f0.
        for (at, size) in [10, 50, 30, 20, 40].into_iter().enumerate() {
            std::fs::write(home.join(format!("f{at}.txt")), "x".repeat(size)).expect("written");
        }
        let data = home.parent().expect("a folder");
        for folder in ["mime", "applications"] {
            std::fs::create_dir(data.join(folder)).expect("made");
        }
        std::fs::write(data.join("mime/globs2"), "50:text/plain:*.txt\n").expect("written");
        let entry = "[Desktop Entry]\nType=Application\nName=Edit\nExec=true %f\n\
                     Categories=TextEditor;\nMimeType=text/plain;\n";
        std::fs::write(data.join("applications/edit.desktop"), entry).expect("written");
    });
    // "Open" is the first line of the menu, and the orders are below it.
    let sort = |files: &mut Files, line: f32| {
        let at = files.ask("item f4.txt");
        std::thread::sleep(SHORT);
        files.click_at((at.0 + 60.0, at.1 + 5.0 + (line + 0.5) * 32.0), LEFT, 1);
        let is_last = line < 2.0;
        until("another order", || {
            let of = |id| files.place(id).map(|[x, y, ..]| (y as i32, x as i32));
            let (two, four) = (of("item f2.txt")?, of("item f4.txt")?);
            ((two < four) == is_last).then_some(())
        });
        std::thread::sleep(SHORT);
    };
    for (digit, arrow) in [(KEY_1, KEY_RIGHT), (KEY_1 + 1, KEY_DOWN)] {
        files.wait_for("item f4.txt");
        files.keyboard.key_down(KEY_CTRL);
        files.keyboard.key_press(digit);
        files.keyboard.key_up(KEY_CTRL);
        std::thread::sleep(SHORT);
        for (goes_on, name) in [(false, "f4.txt"), (true, "f2.txt")] {
            files.click("item f4.txt", LEFT, 1);
            sort(&mut files, 4.0);
            if goes_on {
                files.keyboard.key_press(arrow);
            }
            files.keyboard.key_press(KEY_ENTER);
            let file = icedtea_files::single::address_of(&files.home().join(name));
            let opened = calls.recv_timeout(LONG).expect("it is opened");
            assert_eq!(opened, ("edit".to_owned(), vec![file]), "{digit} {goes_on}");
            // The same again is a slip for a while.
            std::thread::sleep(READ);
            sort(&mut files, 1.0);
        }
    }
}
