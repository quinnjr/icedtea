//! What the user sets is there the next time, and can be set without a pointer.

mod support;

use std::time::Duration;

use icedtea_harness::Compositor;
use icedtea_registry_schema::ColorScheme;
use support::{Files, LEFT, RIGHT, fill, until};

/// For what is not told of: the focus, and a menu that is there.
const PAUSE: Duration = Duration::from_millis(500);
const KEY_ESC: u32 = 1;
const KEY_TAB: u32 = 15;
const KEY_ENTER: u32 = 28;
const KEY_CTRL: u32 = 29;
const KEY_H: u32 = 35;
const KEY_SHIFT: u32 = 42;
const KEY_F10: u32 = 68;
const KEY_UP: u32 = 103;
const KEY_DOWN: u32 = 108;
const KEY_DELETE: u32 = 111;
const KEY_MENU: u32 = 127;

/// A line of a menu that was opened at this point, as the menu is drawn.
fn line(at: (f32, f32), number: u8) -> (f32, f32) {
    (at.0 + 60.0, at.1 + 5.0 + (f32::from(number) + 0.5) * 32.0)
}

fn title(compositor: &Compositor, title: &str) {
    until(title, || {
        let windows = compositor.snapshot().windows;
        windows
            .iter()
            .any(|window| window.title == title)
            .then_some(())
    });
}

fn place(files: &Files, folder: &str) -> String {
    format!("place {}", files.home().join(folder).display())
}

fn gone(files: &Files, id: &str) {
    until(&format!("end of {id}"), || {
        files.place(id).is_none().then_some(())
    });
}

/// The way folders are shown, hidden files and the user's own places are kept for the next window,
/// and the folder inside another one is shown as that one.
// Mutation checks: store nothing when the last window closes; have each folder begin with icons.
#[test]
fn what_one_sets_is_there_the_next_time() {
    let compositor = Compositor::spawn();
    let mut files = Files::open(&compositor, ColorScheme::Dark, |home| {
        fill(home);
        std::fs::write(home.join("Pictures/.hidden"), "").expect("written");
    });
    let holiday = place(&files, "Pictures/Holiday");
    files.click("item Pictures", LEFT, 2);
    files.wait_for("item Holiday");
    files.chord(KEY_CTRL, KEY_H);
    files.wait_for("item .hidden");
    files.click("as_details", LEFT, 1);
    files.wait_for("sort_Name");
    std::thread::sleep(PAUSE);
    let at = files.ask("item Holiday");
    std::thread::sleep(PAUSE);
    files.click_at(line(at, 1), LEFT, 1);
    files.wait_for(&holiday);

    files.close(&compositor);
    files.again(&compositor);
    assert!(
        files.place("sort_Name").is_none(),
        "another folder is as it was"
    );
    files.click(&holiday, LEFT, 1);
    title(&compositor, "Holiday");
    files.wait_for("sort_Name");
    files.click("up", LEFT, 1);
    files.wait_for("item .hidden");

    let [x, y, w, h] = files.wait_for(&holiday);
    let at = (x + w / 2.0, y + h / 2.0);
    files.click_at(at, RIGHT, 1);
    std::thread::sleep(PAUSE);
    files.click_at(line(at, 1), LEFT, 1);
    gone(&files, &holiday);
}

/// Menus open at what has the focus, and a place can be taken away.
// Mutation checks: leave out Shift+F10; have the menu of the folder in any case; have a place
// that everybody has go too.
#[test]
fn places_and_menus_need_no_pointer() {
    let compositor = Compositor::spawn();
    let mut files = Files::open(&compositor, ColorScheme::Dark, fill);
    files.wait_for("item Documents");
    std::thread::sleep(PAUSE);
    let sub = place(&files, "Pictures/Holiday");
    files.click("item Pictures", LEFT, 2);
    files.click("item Holiday", LEFT, 1);
    std::thread::sleep(PAUSE);
    files.chord(KEY_SHIFT, KEY_F10);
    std::thread::sleep(PAUSE);
    // To the second line, whether the first has the focus by now or not.
    files.keyboard.key_press(KEY_ESC);
    std::thread::sleep(PAUSE);
    files.keyboard.key_press(KEY_MENU);
    std::thread::sleep(PAUSE);
    files.keyboard.key_press(KEY_DOWN);
    files.keyboard.key_press(KEY_DOWN);
    files.keyboard.key_press(KEY_ENTER);
    files.wait_for(&sub);

    // The last of the places, to which Up leads from the devices.
    std::thread::sleep(PAUSE);
    let music = place(&files, "Music");
    files.click(&sub, LEFT, 1);
    title(&compositor, "Holiday");
    std::thread::sleep(PAUSE);
    files.chord(KEY_SHIFT, KEY_TAB);
    std::thread::sleep(PAUSE);
    for _ in 0..8 {
        files.keyboard.key_press(KEY_DOWN);
    }
    files.keyboard.key_press(KEY_DELETE);
    std::thread::sleep(PAUSE);
    files.keyboard.key_press(KEY_UP);
    files.keyboard.key_press(KEY_DELETE);
    std::thread::sleep(PAUSE);
    assert!(files.place(&music).is_some());
}
