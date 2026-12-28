//! Every list of a drop-down in the settings, by a real pointer that presses and lets go apart.

#[path = "support/displays.rs"]
mod support;

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use icedtea_harness::{Compositor, OUTPUTS, OutputChange, OutputManagerClient};
use icedtea_settings::app::WIDE_PX;
use support::{Alloc, POLL, REACT, SettingsDriver};

const KEY_ESC: u32 = 1;
const KEY_HOME: u32 = 102;
const KEY_END: u32 = 107;

/// From one click in a list to the next: less than a row.
const STEP: i32 = 20;

/// What is around the rows of a list, at its top and its bottom.
const EDGE: i32 = 8;

/// How long the button is held: what the press does by itself is done by then.
const HELD: Duration = Duration::from_millis(250);

fn open(page: &str, size: (i32, i32), scale: f64, outputs: u32) -> SettingsDriver {
    OUTPUTS.store(outputs, Ordering::Relaxed);
    let compositor = Compositor::spawn();
    let socket = compositor.socket.clone();
    for output in OutputManagerClient::outputs(&socket) {
        let resize = OutputChange::Resize(size.0, size.1);
        OutputManagerClient::apply(&socket, &output.name, resize);
        if scale != 1.0 {
            OutputManagerClient::apply(&socket, &output.name, OutputChange::Scale(scale));
        }
    }
    let mut driver = SettingsDriver::open_in(compositor, "light", page, None);
    driver.wait_shown(page, true);
    // In an output smaller than it wants to be, the window is made to fit after its first frame.
    // The page is made for that width in a frame of its own, which may take longer than what
    // `at_rest` waits.
    let started = Instant::now();
    let widest = (f64::from(size.0) / scale) as i32;
    loop {
        let (root, sidebar) = (driver.at_rest("root"), driver.alloc("sidebar"));
        let is_narrow = root.w < WIDE_PX as i32;
        if root.w <= widest && is_narrow == (sidebar.w < 100) {
            break;
        }
        assert!(started.elapsed() < REACT, "{sidebar:?} in {root:?}");
    }
    driver.find_window();
    driver
}

/// Have the settings find these GTK themes, and no other themes. What it returns has them.
fn with_themes(names: &[&str]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("a directory");
    for name in names {
        let theme = dir.path().join("themes").join(name).join("gtk-3.0");
        std::fs::create_dir_all(&theme).expect("a theme");
        std::fs::write(theme.join("gtk.css"), "").expect("its sheet");
    }
    // SAFETY: each test has a process of its own, and there is no other thread yet.
    unsafe {
        for key in ["HOME", "XDG_DATA_HOME", "XDG_DATA_DIRS", "XCURSOR_PATH"] {
            std::env::set_var(key, dir.path());
        }
    }
    dir
}

fn is_found(driver: &SettingsDriver) -> bool {
    let lines = driver.lines();
    lines
        .iter()
        .any(|line| line.starts_with("msg ThemesListed"))
}

/// Wait until the page shows what is installed. The lists on it are off before, and in other places.
fn wait_found(driver: &SettingsDriver) {
    let is_painted = || {
        let lines = driver.lines();
        let mut lines = lines
            .iter()
            .skip_while(|line| !line.starts_with("msg ThemesListed"));
        lines.any(|line| line.starts_with("frame "))
    };
    let started = Instant::now();
    while !is_painted() {
        assert!(started.elapsed() < REACT * 4, "nothing is found");
        std::thread::sleep(POLL);
    }
}

/// Scroll until all of the button is in the window, and say where it is then.
fn scroll_to(driver: &mut SettingsDriver, id: &str) -> Alloc {
    let root = driver.alloc("root");
    let mut at = driver.at_rest(id);
    // The pages end where the bar begins that is there with something to save.
    let end = |driver: &SettingsDriver| {
        let pages = driver.alloc("pages");
        pages.y + pages.h
    };
    while at.y + at.h > end(driver) {
        driver.wheel(root.x + root.w - 14, root.y + root.h / 2, 60.0);
        let started = Instant::now();
        while driver.alloc(id) == at {
            assert!(started.elapsed() < REACT, "{at:?} is not in {root:?}");
            std::thread::sleep(POLL);
        }
        // It goes there in steps, of which one may take a while.
        std::thread::sleep(HELD * 2);
        at = driver.at_rest(id);
    }
    assert!(at.y > root.y, "{at:?} is not in {root:?}");
    at
}

/// Click in the list of `id` at every place down it, with the list at its start and the last rows
/// with it at its end, and say what `state` is after each, and whether the list is above its
/// button. It is there for as long as the button of the pointer is held, and gone after.
fn click_all(driver: &mut SettingsDriver, id: &str, state: &str) -> ([Vec<String>; 2], bool) {
    let list_id = format!("{id}_list");
    let mut is_above = false;
    let chosen = [KEY_HOME, KEY_END].map(|key| {
        let mut chosen = Vec::new();
        // From the edge that the list is at.
        let mut from_edge = 2;
        loop {
            // What there is to save, or not any more, has a bar come or go below the page.
            let button = scroll_to(driver, id);
            driver.click(button.x + button.w / 2, button.y + button.h / 2);
            driver.wait_shown(&list_id, true);
            driver.press_key(key);
            let list = driver.at_rest(&list_id);
            is_above = list.y < button.y;
            let most = if key == KEY_HOME {
                list.h
            } else {
                list.h.min(80)
            };
            if from_edge >= most {
                driver.press_key(KEY_ESC);
                driver.wait_shown(&list_id, false);
                return chosen;
            }
            let down = if key == KEY_HOME {
                from_edge
            } else {
                list.h - from_edge
            };
            let (x, y) = (list.x + list.w / 3, list.y + down);
            driver.press(x, y);
            std::thread::sleep(HELD);
            let what = format!("{id}: {down} px down {list:?}, of {button:?}");
            assert!(driver.is_shown(&list_id), "gone while held, {what}");
            driver.release(x, y);
            std::thread::sleep(HELD);
            if from_edge < EDGE && driver.is_shown(&list_id) {
                driver.press_key(KEY_ESC);
                driver.wait_shown(&list_id, false);
            } else {
                driver.wait_shown(&list_id, false);
                chosen.push(driver.state(state).unwrap_or_else(|| panic!("{what}")));
            }
            from_edge += STEP;
        }
    });
    (chosen, is_above)
}

/// All the `rows` can be chosen: in order from the first one on with the list at its start, and
/// from the last one back with it at its end.
fn assert_all([mut start, mut end]: [Vec<String>; 2], rows: &[&str], what: &str) {
    start.dedup();
    end.dedup();
    end.reverse();
    let rows: Vec<String> = rows.iter().map(ToString::to_string).collect();
    assert!(rows.starts_with(&start), "{what}: {start:?}");
    assert!(rows.ends_with(&end), "{what}: {end:?}");
    assert!(
        start.len() + end.len() >= rows.len(),
        "{what}: {start:?} {end:?}"
    );
}

/// In an output of `size`. Says which lists were above their buttons.
fn every_row(size: (i32, i32), scale: f64) -> [bool; 4] {
    let _themes = with_themes(&["Arc", "Arc-Dark", "Old"]);
    let turns = ["0", "1", "2", "3", "4", "5", "6", "7"];
    [
        (
            "appearance",
            "appearance_bar_position",
            "appearance.bar_position",
            &["top", "bottom"][..],
        ),
        (
            "displays",
            "displays_transform",
            "displays.transform",
            &turns,
        ),
        (
            "themes",
            "themes_gtk",
            "themes.gtk",
            &["none", "Adwaita", "Arc", "Arc-Dark", "Old"],
        ),
        (
            "themes",
            "themes_cursor_size",
            "themes.cursor_size",
            &["0", "24", "32", "48", "64", "96"],
        ),
    ]
    .map(|(page, id, state, rows)| {
        let mut driver = open(page, size, scale, 1);
        if page == "themes" {
            wait_found(&driver);
        }
        let (chosen, is_above) = click_all(&mut driver, id, state);
        let what = format!("{id} at {size:?} {scale}, above: {is_above}");
        assert_all(chosen, rows, &what);
        is_above
    })
}

/// Each list takes the click that began on it, wherever on the page and on the screen it is, and
/// whatever of the page is below it.
// Mutation checks: leave the press to what the drop-down is in; have `leave_layers` take the list
// to be where its button is.
#[test]
fn every_row_can_be_clicked() {
    let above = every_row((1280, 800), 1.0);
    assert!(above.contains(&false), "{above:?}");
}

#[test]
fn every_row_can_be_clicked_at_a_scale_between() {
    every_row((1600, 1000), 1.25);
}

#[test]
fn every_row_can_be_clicked_at_twice_the_scale() {
    every_row((2560, 1600), 2.0);
}

#[test]
fn every_row_can_be_clicked_in_the_smallest_window() {
    let above = every_row((630, 388), 1.0);
    assert!(above.contains(&true), "{above:?}");
}

/// The other lists of the displays, of which there are two here.
#[test]
fn every_screen_and_place_can_be_clicked() {
    let mut driver = open("displays", (1280, 800), 1.0, 2);
    for (id, state, least) in [
        ("displays_resolution", "displays.dirty", 1),
        ("displays_refresh", "displays.dirty", 1),
        ("displays_place", "displays.position", 2),
        ("displays_screen", "displays.selected", 2),
    ] {
        driver.wait_shown(id, true);
        let (chosen, _) = click_all(&mut driver, id, state);
        let mut all = chosen.concat();
        all.sort();
        all.dedup();
        assert!(all.len() >= least, "{id}: {all:?}");
    }
}

/// Before it is known what is installed the lists are off: they would get other rows under the
/// pointer, and the first click would be lost. After it the first click counts.
// Mutation check: have the lists on from the start.
#[test]
fn no_list_opens_before_all_is_found() {
    let home = with_themes(&["Arc", "Old"]);
    // Links through links, which take a while to follow: the look is not done when the page is there.
    let links = home.path().join("links");
    std::fs::create_dir_all(links.join("l0")).expect("a directory");
    let link = |to: &str, from: std::path::PathBuf| {
        std::os::unix::fs::symlink(to, from).expect("a link");
    };
    for i in 1..37 {
        link(&format!("l{}", i - 1), links.join(format!("l{i}")));
    }
    let mut dirs = vec![home.path().to_owned()];
    for i in 0..8 {
        let dir = home.path().join(format!("more{i}"));
        std::fs::create_dir_all(dir.join("themes")).expect("a directory");
        for j in 0..4000 {
            link("../../links/l36", dir.join(format!("themes/{j}")));
        }
        dirs.push(dir);
    }
    let dirs = std::env::join_paths(dirs).expect("no colon in them");
    // SAFETY: the test has a process of its own, and there is no other thread yet.
    unsafe {
        std::env::set_var("XDG_DATA_DIRS", dirs);
    }

    let mut driver = open("themes", (1280, 800), 1.0, 1);
    let click = |driver: &mut SettingsDriver| {
        let button = driver.at_rest("themes_gtk");
        driver.click(button.x + button.w / 2, button.y + button.h / 2);
    };
    click(&mut driver);
    std::thread::sleep(HELD);
    assert!(!is_found(&driver), "too soon to prove anything");
    assert!(!driver.is_shown("themes_gtk_list"));

    wait_found(&driver);
    click(&mut driver);
    driver.wait_shown("themes_gtk_list", true);
    let list = driver.at_rest("themes_gtk_list");
    // The third of four.
    let (x, y) = (list.x + list.w / 3, list.y + list.h * 5 / 8);
    driver.press(x, y);
    std::thread::sleep(HELD);
    driver.release(x, y);
    assert!(driver.wait_state("themes.gtk", "Arc", REACT));
}
