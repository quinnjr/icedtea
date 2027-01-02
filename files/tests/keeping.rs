//! What the user sets is there the next time, and can be set without a pointer. A way that is long
//! or typed leads where it says.

mod support;

use std::time::Duration;

use icedtea_harness::{Compositor, InputMethodClient};
use icedtea_registry_schema::ColorScheme;
use support::{Files, LEFT, POLL, RIGHT, fill, until};

/// For what is not told of: the focus, and a menu that is there.
const PAUSE: Duration = Duration::from_millis(500);
const KEY_ESC: u32 = 1;
const KEY_BACKSPACE: u32 = 14;
const KEY_ENTER: u32 = 28;
const KEY_CTRL: u32 = 29;
const KEY_A: u32 = 30;
const KEY_H: u32 = 35;
const KEY_F: u32 = 33;
const KEY_L: u32 = 38;
const KEY_SHIFT: u32 = 42;
const KEY_X: u32 = 45;
const KEY_V: u32 = 47;
const KEY_F10: u32 = 68;
const KEY_HOME: u32 = 102;
const KEY_UP: u32 = 103;
const KEY_LEFT: u32 = 105;
const KEY_RIGHT: u32 = 106;
const KEY_END: u32 = 107;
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
    files.click("as_details", LEFT, 1);
    files.wait_for("sort_Name");
    std::thread::sleep(PAUSE);
    let at = files.ask("item Holiday");
    std::thread::sleep(PAUSE);
    files.click_at(line(at, 1), LEFT, 1);
    files.wait_for(&holiday);

    // What is set at the very end is stored too.
    files.chord(KEY_CTRL, KEY_H);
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

    // The focus is on what was clicked, which is the last of the places.
    std::thread::sleep(PAUSE);
    let above = place(&files, "Videos");
    files.click(&sub, LEFT, 1);
    title(&compositor, "Holiday");
    std::thread::sleep(PAUSE);
    files.keyboard.key_press(KEY_UP);
    files.keyboard.key_press(KEY_DELETE);
    files.keyboard.key_press(KEY_DOWN);
    files.keyboard.key_press(KEY_DELETE);
    gone(&files, &sub);
    assert!(files.place(&above).is_some());

    // The folder has its menu from the others, and a place of one's own has one itself.
    std::thread::sleep(PAUSE);
    files.keyboard.key_press(KEY_MENU);
    std::thread::sleep(PAUSE);
    files.keyboard.key_press(KEY_DOWN);
    files.keyboard.key_press(KEY_ENTER);
    files.click(&sub, LEFT, 1);
    std::thread::sleep(PAUSE);
    files.keyboard.key_press(KEY_MENU);
    std::thread::sleep(PAUSE);
    files.keyboard.key_press(KEY_DOWN);
    files.keyboard.key_press(KEY_DOWN);
    files.keyboard.key_press(KEY_ENTER);
    gone(&files, &sub);
}

/// In a field the keys are those of its text: none leads to another folder, opens the menu of the
/// items or takes anything away. Once the list has the keyboard again, they do what they did.
// Mutation checks: have the window ask first; let what the field has no use for go on; leave the
// keyboard in a field that is empty.
#[test]
fn a_field_has_its_keys_for_itself() {
    let compositor = Compositor::spawn();
    let mut files = Files::open(&compositor, ColorScheme::Dark, fill);
    files.wait_for("item Documents");
    std::thread::sleep(PAUSE);
    files.click("item Pictures", LEFT, 2);
    title(&compositor, "Pictures");
    files.wait_for("item lake.png");
    std::thread::sleep(PAUSE);
    files.chord(KEY_CTRL, KEY_F);
    std::thread::sleep(PAUSE);
    files.type_text("lakr");
    gone(&files, "item lake.png");
    files.keyboard.key_press(KEY_BACKSPACE);
    files.wait_for("item lake.png");
    for _ in 0..5 {
        files.keyboard.key_press(KEY_BACKSPACE);
    }
    files.wait_for("item studio.png");
    for key in [KEY_DELETE, KEY_MENU] {
        files.keyboard.key_press(key);
    }
    files.chord(KEY_SHIFT, KEY_F10);
    std::thread::sleep(PAUSE);
    // In the order it has in what is typed, not at an item or in a menu.
    files.type_text("st");
    gone(&files, "item lake.png");
    for key in [KEY_HOME, KEY_RIGHT, KEY_LEFT, KEY_DELETE, KEY_END] {
        files.keyboard.key_press(key);
    }
    files.type_text("u");
    std::thread::sleep(PAUSE);
    files.wait_for("item studio.png");
    gone(&files, "item night-walk.png");
    title(&compositor, "Pictures");
    files.chord(KEY_CTRL, KEY_A);
    files.chord(KEY_CTRL, KEY_X);
    files.wait_for("item night-walk.png");
    files.chord(KEY_CTRL, KEY_V);
    gone(&files, "item night-walk.png");
    files.keyboard.key_press(KEY_ESC);
    files.wait_for("item night-walk.png");

    files.chord(KEY_CTRL, KEY_L);
    files.wait_for("path");
    std::thread::sleep(PAUSE);
    files.keyboard.key_press(KEY_END);
    for _ in 0.."Pictures".len() {
        files.keyboard.key_press(KEY_BACKSPACE);
    }
    files.type_text("Musicx");
    files.keyboard.key_press(KEY_BACKSPACE);
    files.keyboard.key_press(KEY_MENU);
    files.keyboard.key_press(KEY_ENTER);
    title(&compositor, "Music");
    gone(&files, "path");

    // From an empty field it leads to the items, where Backspace is for the folder.
    files.chord(KEY_CTRL, KEY_F);
    std::thread::sleep(PAUSE);
    files.keyboard.key_press(KEY_ESC);
    std::thread::sleep(PAUSE);
    files.keyboard.key_press(KEY_BACKSPACE);
    title(&compositor, "Pictures");
}

/// What has been scrolled to is still in view when the keyboard comes back to the list.
// Mutation check: show the beginning of a list that gets the focus.
#[test]
fn the_list_stays_where_it_is_when_a_field_is_left() {
    let compositor = Compositor::spawn();
    let mut files = Files::open(&compositor, ColorScheme::Dark, |home| {
        for at in 0..150 {
            std::fs::write(home.join(format!("f{at:03}")), "").expect("written");
        }
    });
    let [x, y, w, h] = files.wait_for("middle");
    let [_, start, ..] = files.wait_for("item f000");
    files.point_at((x + w / 2.0, y + h / 2.0));
    files.turn(20);
    let moved = || files.place("item f000").filter(|at| at[1] < start - 400.0);
    until("another part", moved);
    std::thread::sleep(PAUSE * 2);
    let before = files.wait_for("item f000");
    for (field, leaves) in [
        (KEY_L, KEY_ESC),
        (KEY_F, KEY_ENTER),
        (KEY_F, KEY_ESC),
        (KEY_F, KEY_DOWN),
    ] {
        files.chord(KEY_CTRL, field);
        std::thread::sleep(PAUSE);
        files.keyboard.key_press(leaves);
        std::thread::sleep(PAUSE);
        assert_eq!(files.wait_for("item f000"), before, "{field} {leaves}");
    }
}

/// The folder that is open is all there also where a pixel is no pixel of the screen.
// Mutation check: go by less for the button before the folders than it has.
#[test]
fn a_long_way_fits_at_each_scale() {
    let compositor = Compositor::spawn();
    let above = "Of all the years we had/Two thousand and seven/In the high mountains";
    for scale in [1.25, 1.75] {
        compositor.set_output_scale_for_test(scale);
        std::thread::sleep(PAUSE);
        let mut files = Files::open(&compositor, ColorScheme::Dark, |home| {
            for at in 1..=12 {
                std::fs::create_dir_all(home.join(above).join("i".repeat(at))).expect("made");
            }
        });
        files.wait_for("item Of%20all%20the%20years%20we%20had");
        std::thread::sleep(PAUSE);
        for at in 1..=12 {
            let name = "i".repeat(at);
            files.chord(KEY_CTRL, KEY_L);
            files.wait_for("path");
            std::thread::sleep(PAUSE / 2);
            files.type_text(&format!("~/{above}/{name}"));
            files.keyboard.key_press(KEY_ENTER);
            title(&compositor, &name);
            gone(&files, "path");
            std::thread::sleep(PAUSE);
            let path = files.home().join(above).join(&name).display().to_string();
            let [left, _, wide, _] = files.wait_for(&format!("crumb {}", path.replace(' ', "%20")));
            let [x, _, width, _] = files.wait_for("crumbs");
            files.wait_for("more");
            let free = x + width - (left + wide);
            assert!(free >= 0.0, "{scale}, {name}: it sticks out by {free}");
        }
    }
}

/// A way that there is no room for is all there, in a menu and behind it, and gets its room back.
// Mutation checks: leave out the first folder; go by what was guessed; do not look again when the
// window is another size.
#[test]
fn a_long_way_has_its_start_in_a_menu() {
    let compositor = Compositor::spawn();
    let names = [
        "Pictures",
        "Of all the years we had",
        "Two thousand and seven",
        "In the high mountains",
        "At night",
    ];
    let deep = names.iter().collect::<std::path::PathBuf>();
    let mut files = Files::open(&compositor, ColorScheme::Dark, |home| {
        fill(home);
        std::fs::create_dir_all(home.join(&deep).join("WWWWWWWWWWWWWWWWWWWW")).expect("made");
    });
    files.wait_for("item Documents");
    std::thread::sleep(PAUSE);
    files.chord(KEY_CTRL, KEY_L);
    files.wait_for("path");
    std::thread::sleep(PAUSE);
    files.type_text(
        "~/Pictures/Of all the years we had/Two thousand and seven/In the high mountains/At night",
    );
    files.keyboard.key_press(KEY_ENTER);
    title(&compositor, "At night");
    gone(&files, "path");
    let crumb = |files: &Files, at: usize| {
        let path = files
            .home()
            .join(names[..at].iter().collect::<std::path::PathBuf>());
        let name = path.display().to_string().replace(' ', "%20");
        files.place(&format!("crumb {}", name.trim_end_matches('/')))
    };
    std::thread::sleep(PAUSE);
    let [x, _, width, _] = files.wait_for("crumbs");
    files.wait_for("more");
    let shown: Vec<_> = (0..=names.len()).map(|at| crumb(&files, at)).collect();
    assert!(
        shown[0].is_none() && shown[names.len()].is_some(),
        "{shown:?}"
    );
    for [left, _, wide, _] in shown.iter().flatten() {
        assert!(*left >= x && left + wide <= x + width, "{shown:?}");
    }
    // The first of all is the last line.
    let hidden = shown.iter().filter(|crumb| crumb.is_none()).count();
    let [x, y, _, h] = files.wait_for("more");
    files.click("more", LEFT, 1);
    std::thread::sleep(PAUSE);
    files.click_at(line((x, y + h), hidden as u8 - 1), LEFT, 1);
    title(&compositor, "Home");
    gone(&files, "more");
    assert!(crumb(&files, 0).is_some());
}

/// What is typed takes the place of what was there. What is not there keeps the field, with why,
/// and Escape the folder.
// Mutation checks: add it to what was there; close the field; go to the nearest folder instead.
#[test]
fn a_way_can_be_typed() {
    let compositor = Compositor::spawn();
    let mut files = Files::open(&compositor, ColorScheme::Dark, fill);
    files.wait_for("item Documents");
    std::thread::sleep(PAUSE);
    let go_to = |files: &mut Files, text: &str| {
        files.chord(KEY_CTRL, KEY_L);
        files.wait_for("path");
        std::thread::sleep(PAUSE);
        files.type_text(text);
        files.keyboard.key_press(KEY_ENTER);
    };
    go_to(&mut files, "Pictures/../Pictures/Holiday");
    title(&compositor, "Holiday");
    go_to(&mut files, "../nowhere");
    files.wait_for("notice");
    assert!(files.place("path").is_some());
    files.keyboard.key_press(KEY_ESC);
    gone(&files, "path");
    gone(&files, "notice");
    title(&compositor, "Holiday");
    // A file is shown in its folder.
    go_to(&mut files, "~/notes.txt");
    title(&compositor, "Home");
    files.wait_for("open");
    std::thread::sleep(POLL);
}

/// Both fields take what an input method makes, and nothing of it before it is done.
// Mutation checks: filter by what is still being composed; do not have the whole path selected.
#[test]
fn an_input_method_can_be_used_in_both_fields() {
    let compositor = Compositor::spawn();
    let mut method = InputMethodClient::spawn(&compositor.socket);
    let mut files = Files::open(&compositor, ColorScheme::Dark, |home| {
        fill(home);
        std::fs::create_dir(home.join("文档")).expect("made");
    });
    files.wait_for("item Documents");
    std::thread::sleep(PAUSE);
    files.chord(KEY_CTRL, KEY_F);
    assert!(method.wait_until(|it| it.activates() == 1));
    method.send_commit(Some("wen"), None, None);
    std::thread::sleep(PAUSE);
    assert!(files.place("item Documents").is_some(), "it is not done");
    method.send_commit(None, Some("文"), None);
    gone(&files, "item Documents");
    files.keyboard.key_press(KEY_ESC);
    files.wait_for("item Documents");

    files.chord(KEY_CTRL, KEY_L);
    let is_new = |it: &InputMethodClient| it.activates() > it.deactivates() && it.activates() >= 2;
    assert!(method.wait_until(is_new));
    std::thread::sleep(PAUSE);
    method.pump();
    method.send_commit(Some("wen dang"), None, None);
    std::thread::sleep(PAUSE);
    method.send_commit(None, Some("~/文档"), None);
    std::thread::sleep(PAUSE);
    files.keyboard.key_press(KEY_ENTER);
    title(&compositor, "文档");
}
