//! The program as it is used, in a compositor.

mod support;

use icedtea_harness::{Compositor, ScreencopyClient};
use icedtea_registry_schema::ColorScheme;
use std::time::Duration;
use support::{Files, LEFT, RIGHT, fill, until};

/// For what is not told of: the focus, and a menu that is there.
const PAUSE: Duration = Duration::from_millis(500);
const KEY_1: u32 = 2;
const KEY_BACKSPACE: u32 = 14;
const KEY_TAB: u32 = 15;
const KEY_ENTER: u32 = 28;
const KEY_CTRL: u32 = 29;
const KEY_SHIFT: u32 = 42;
const KEY_HOME: u32 = 102;
const KEY_RIGHT: u32 = 106;
const KEY_END: u32 = 107;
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

/// The arrows go through the items, and those come into view, also in a folder one has come back to
/// and in the other view. Return opens the item, and presses no button.
// Mutation checks: have the focus stay on the list; have it go to no list that is new.
#[test]
fn the_keyboard_is_with_the_items_wherever_one_goes() {
    let compositor = Compositor::spawn();
    let mut files = Files::open(&compositor, ColorScheme::Dark, |home| {
        for at in 0..60 {
            std::fs::create_dir(home.join(format!("f{at:02}"))).expect("made");
        }
    });
    let title = || Some(compositor.snapshot().windows.into_iter().next()?.title);
    let titled = |name: &str| {
        until(name, || title().filter(|title| title == name));
        std::thread::sleep(PAUSE);
    };
    let go_to = |files: &mut Files, key: u32, item: &str| {
        files.keyboard.key_press(key);
        until(item, || {
            let [_, y, _, h] = files.place(&format!("item {item}"))?;
            let [_, top, _, height] = files.place("scroller")?;
            (y >= top - 1.0 && y + h <= top + height + 1.0).then_some(())
        });
    };
    files.wait_for("item f00");
    titled("Home");
    for (digit, view) in [(KEY_1 + 1, "a table"), (KEY_1, "icons")] {
        files.keyboard.key_down(KEY_CTRL);
        files.keyboard.key_press(digit);
        files.keyboard.key_up(KEY_CTRL);
        until(view, || {
            (files.place("heads").is_some() == (digit != KEY_1)).then_some(())
        });
        std::thread::sleep(PAUSE);
        for _ in 0..2 {
            go_to(&mut files, KEY_END, "f59");
            files.keyboard.key_press(KEY_ENTER);
            titled("f59");
            files.keyboard.key_press(KEY_BACKSPACE);
            titled("Home");
            go_to(&mut files, KEY_HOME, "f00");
            files.keyboard.key_press(KEY_ENTER);
            titled("f00");
            files.keyboard.key_press(KEY_BACKSPACE);
            titled("Home");
        }
    }
    for view in ["as_icons", "as_details"] {
        // Who has clicked a button for the view goes on with the items.
        if view == "as_details" {
            files.click(view, LEFT, 1);
            files.wait_for("heads");
            std::thread::sleep(PAUSE);
        }
        go_to(&mut files, KEY_END, "f59");
        // Scrolled out of view, it is shown first and opened then.
        files.click("item f58", LEFT, 1);
        for _ in 0..20 {
            files.turn(-10);
            std::thread::sleep(Duration::from_millis(20));
        }
        until("the first one", || {
            let [_, y, ..] = files.place("item f00")?;
            let [_, top, ..] = files.place("scroller")?;
            (y >= top - 1.0).then_some(())
        });
        std::thread::sleep(PAUSE);
        go_to(&mut files, KEY_ENTER, "f58");
        std::thread::sleep(PAUSE);
        assert_eq!(title().as_deref(), Some("Home"));
        files.keyboard.key_press(KEY_ENTER);
        titled("f58");
        files.keyboard.key_press(KEY_BACKSPACE);
        titled("Home");
    }
}

/// Tab goes to the items once, to the one that is selected, and on from there. So it does with the
/// places, and those are before.
// Mutation check: leave out that the list is one stop.
#[test]
fn the_items_are_one_stop_for_tab() {
    let compositor = Compositor::spawn();
    let mut files = Files::open(&compositor, ColorScheme::Dark, |home| {
        for at in 0..9 {
            std::fs::create_dir(home.join(format!("f{at}"))).expect("made");
        }
    });
    let titled = |name: &str| {
        until(name, || {
            let windows = compositor.snapshot().windows.into_iter();
            windows
                .map(|window| window.title)
                .find(|title| title == name)
        });
        std::thread::sleep(PAUSE);
    };
    let back = |files: &mut Files| {
        files.keyboard.key_down(KEY_SHIFT);
        files.keyboard.key_press(KEY_TAB);
        files.keyboard.key_up(KEY_SHIFT);
        std::thread::sleep(PAUSE);
    };
    titled("Home");
    files.click("item f5", LEFT, 1);
    files.wait_for("open");
    std::thread::sleep(PAUSE);
    back(&mut files);
    files.keyboard.key_press(KEY_TAB);
    std::thread::sleep(PAUSE);
    files.keyboard.key_press(KEY_ENTER);
    titled("f5");
    files.keyboard.key_press(KEY_BACKSPACE);
    titled("Home");
    back(&mut files);
    files.keyboard.key_press(KEY_ENTER);
    titled("This computer");
}

/// The button of the view that there is stays lit, however often it is pressed, and the other one
/// is not. The one of the panel is on and off by turns.
// Mutation check: leave the group out.
#[test]
fn the_button_of_the_view_stays_lit() {
    let compositor = Compositor::spawn();
    let mut files = Files::open(&compositor, ColorScheme::Dark, fill);
    let mut screen = ScreencopyClient::spawn(&compositor.socket);
    let mut lit = |files: &mut Files| {
        // Off the buttons, which are lighter under the pointer.
        files.point_at((300.0, 20.0));
        std::thread::sleep(PAUSE);
        let window = compositor.snapshot().windows[0].geometry;
        let frame = screen.capture();
        ["as_icons", "as_details", "with_panel"].map(|id| {
            let [x, y, _, h] = files.wait_for(id);
            let (x, y) = (window.x as f32 + x + 6.0, window.y as f32 + 28.0 + y + h);
            // The line below it is of the accent, and is all blue.
            (y as usize - 4..y as usize).any(|y| {
                let at = y * frame.stride as usize + x as usize * 4;
                let px = &frame.bytes[at..at + 3];
                px[0] > px[2] + 60
            })
        })
    };
    files.wait_for("item Documents");
    assert_eq!(lit(&mut files), [true, false, true]);
    for (id, expected) in [
        ("as_icons", [true, false, true]),
        ("as_details", [false, true, true]),
        ("as_details", [false, true, true]),
        ("with_panel", [false, true, false]),
        ("with_panel", [false, true, true]),
        ("as_icons", [true, false, true]),
    ] {
        files.click(id, LEFT, 1);
        assert_eq!(lit(&mut files), expected, "{id}");
    }
}
