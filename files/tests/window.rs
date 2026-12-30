//! The program as it is used, in a compositor.

mod support;

use icedtea_harness::Compositor;
use icedtea_registry_schema::ColorScheme;
use std::time::Duration;
use support::{Files, LEFT, RIGHT, fill, until};

/// For what is not told of: the focus, and a menu that is there.
const PAUSE: Duration = Duration::from_millis(500);
const KEY_BACKSPACE: u32 = 14;
const KEY_ENTER: u32 = 28;
const KEY_RIGHT: u32 = 106;
const KEY_DOWN: u32 = 108;

/// Folders open on a double click and not on a single one, a right click has a menu that does what
/// it says, and the program ends with its window.
// Mutation checks: activate on a single click; place the menu by the item instead of the middle.
#[test]
fn it_can_be_looked_around_in() {
    let compositor = Compositor::spawn();
    let mut files = Files::open(&compositor, ColorScheme::Dark, |home| {
        fill(home);
        std::fs::write(home.join("Documents/a.txt"), "x").expect("written");
        std::fs::write(home.join("Documents/b.txt"), "x".repeat(500)).expect("written");
    });
    // The keyboard is with the folder from the start, and back in it after another one.
    files.wait_for("item Documents");
    std::thread::sleep(PAUSE);
    let title = || Some(compositor.snapshot().windows.into_iter().next()?.title);
    let titled = |name: &str| until(name, || title().filter(|title| title == name));
    files.keyboard.key_press(KEY_RIGHT);
    files.keyboard.key_press(KEY_ENTER);
    titled("Documents");
    files.wait_for("item a.txt");
    std::thread::sleep(PAUSE);
    files.keyboard.key_press(KEY_BACKSPACE);
    titled("Home");
    files.wait_for("item Documents");

    files.click("item Documents", LEFT, 1);
    // What is selected can be opened, and has a button for that.
    let [_, y, ..] = files.wait_for("open");
    assert!(y > 0.0);
    std::thread::sleep(PAUSE);
    assert_eq!(title().as_deref(), Some("Home"));
    files.click("item Documents", LEFT, 2);
    titled("Documents");
    let places = |files: &Files| {
        let of = |id| files.place(id).map(|[x, y, ..]| (y as i32, x as i32));
        Some((of("item a.txt")?, of("item b.txt")?))
    };
    let (a, b) = until("the files", || places(&files));
    assert!(a < b, "{a:?} {b:?}");

    files.click("as_details", LEFT, 1);
    let (a, b) = until("a table", || places(&files).filter(|(a, b)| a.0 != b.0));
    assert!(a < b);
    // By its last row: to sort by size. It opens at the point that was clicked.
    let [x, y, w, h] = files.wait_for("item a.txt");
    let at = (x + w / 2.0, y + h / 2.0);
    files.click_at(at, RIGHT, 1);
    std::thread::sleep(PAUSE);
    files.click_at((at.0 + 60.0, at.1 + 5.0 + 3.5 * 32.0), LEFT, 1);
    until("the larger one first", || {
        places(&files).filter(|(a, b)| b < a)
    });

    files.click("back", LEFT, 1);
    titled("Home");
    // The close button of the title bar, which is above what is the program's own.
    let width = compositor.snapshot().windows[0].geometry.width as f32;
    files.click_at((width - 20.0, -14.0), LEFT, 1);
    let ended = until("end", || files.child.try_wait().expect("a child"));
    assert!(ended.success(), "{ended}");
}

/// Return opens what the user has gone to. In a folder that was just opened that is nothing, not
/// even what has the place and the name of what was opened before; an arrow goes to the first.
// Mutation check: have the lists keep the number of the item.
#[test]
fn return_opens_nothing_in_a_folder_one_has_just_come_to() {
    let compositor = Compositor::spawn();
    for layout in ["as_icons", "as_details"] {
        let mut files = Files::open(&compositor, ColorScheme::Dark, |home| {
            for folder in ["one", "three", "two/first", "two/second", "two/two"] {
                std::fs::create_dir_all(home.join(folder)).expect("made");
            }
        });
        let pid = files.child.id();
        let titled = |name: &str| {
            until(name, || {
                let windows = compositor.snapshot().windows.into_iter();
                let mut ours = windows.filter(|window| window.pid == pid);
                ours.next().filter(|window| window.title == name)
            });
        };
        files.click(layout, LEFT, 1);
        if layout == "as_details" {
            // The items are elsewhere from then on.
            files.wait_for("heads");
        }
        files.click("item two", LEFT, 1);
        files.wait_for("open");
        std::thread::sleep(PAUSE);
        files.keyboard.key_press(KEY_ENTER);
        titled("two");
        std::thread::sleep(PAUSE);
        files.keyboard.key_press(KEY_ENTER);
        // In "two/two", which has its name and its place, there would be nothing to go on to.
        std::thread::sleep(PAUSE);
        files.keyboard.key_press(KEY_DOWN);
        std::thread::sleep(PAUSE);
        files.keyboard.key_press(KEY_ENTER);
        titled("first");
    }
}
