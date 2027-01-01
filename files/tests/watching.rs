//! A window shows by itself what changes in its folder, and lets a folder that never rests be.

mod support;

use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use icedtea_harness::{Compositor, DbCommand};
use icedtea_registry_schema::ColorScheme;
use support::{Files, LEFT, LONG, fill, until};

fn is_there(files: &Files, item: &str, is_there: bool) {
    let what = format!("{item}, there: {is_there}");
    until(&what, || {
        let place = files.place(&format!("item {item}"));
        (place.is_some() == is_there).then_some(())
    });
}

/// How much of the time the program is busy, in hundredths.
fn load(files: &Files) -> f64 {
    const TIME: Duration = Duration::from_secs(4);
    let (before, start) = (files.busy(), Instant::now());
    std::thread::sleep(TIME);
    (files.busy() - before).as_secs_f64() / start.elapsed().as_secs_f64() * 100.0
}

/// Writes to a file in `folder`, and makes and removes others, until this is dropped.
struct Builds(Arc<AtomicBool>, Option<std::thread::JoinHandle<()>>);

impl Builds {
    fn in_folder(folder: &Path) -> Self {
        let (folder, goes_on) = (folder.to_path_buf(), Arc::new(AtomicBool::new(true)));
        let wanted = Arc::clone(&goes_on);
        let work = move || {
            let mut download = std::fs::File::create(folder.join("download")).expect("made");
            for at in 0_usize.. {
                if !wanted.load(Ordering::Relaxed) {
                    return;
                }
                download.write_all(&[0; 4096]).expect("written");
                let name = |at: usize| folder.join(format!("part {}", at % 500));
                std::fs::write(name(at), "x").expect("written");
                let _ = std::fs::remove_file(name(at + 250));
                std::thread::sleep(Duration::from_micros(300));
            }
        };
        Self(goes_on, Some(std::thread::spawn(work)))
    }
}

impl Drop for Builds {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
        self.1.take().map(std::thread::JoinHandle::join);
    }
}

/// What comes, goes and gets another name is shown, and the item in use stays the one in use, also
/// for the keyboard. A folder that is removed leads to the one above it.
// Mutation checks: do not watch; select by place; have the change wait for a frame that is not
// asked for.
#[test]
fn a_folder_shows_what_changes_by_itself() {
    let compositor = Compositor::spawn();
    let mut files = Files::open(&compositor, ColorScheme::Dark, |home| {
        fill(home);
        for name in ["b", "d"] {
            std::fs::create_dir(home.join("Documents").join(name)).expect("made");
        }
    });
    let documents = files.home().join("Documents");
    files.click("item Documents", LEFT, 2);
    files.click("item d", LEFT, 1);
    let before = files.wait_for("item d");
    for name in ["a", "c"] {
        std::fs::create_dir(documents.join(name)).expect("made");
        is_there(&files, name, true);
    }
    assert_ne!(files.wait_for("item d"), before, "others came before it");
    std::fs::remove_dir(documents.join("a")).expect("removed");
    is_there(&files, "a", false);
    std::fs::rename(documents.join("d"), documents.join("0")).expect("renamed");
    is_there(&files, "0", true);
    std::fs::write(documents.join("0/inside"), "").expect("written");
    files.keyboard.key_press(28);
    is_there(&files, "inside", true);

    std::fs::remove_dir_all(documents.join("0")).expect("removed");
    is_there(&files, "b", true);
    assert!(files.place("notice").is_some(), "it says why");
}

/// What one looks at stays where it is, whatever comes above it.
// Mutation check: do not have the view go with it.
#[test]
fn what_is_in_view_stays_there() {
    let compositor = Compositor::spawn();
    let mut files = Files::open(&compositor, ColorScheme::Dark, |home| {
        for at in 0..150 {
            std::fs::write(home.join(format!("f{at:03}")), "").expect("written");
        }
    });
    files.click("as_details", LEFT, 1);
    files.wait_for("sort_Name");
    let [x, y, w, h] = files.wait_for("middle");
    files.point_at((x + w / 2.0, y + h / 2.0));
    let [_, start, ..] = files.wait_for("item f000");
    files.turn(20);
    let moved = || files.place("item f000").filter(|at| at[1] < start - 400.0);
    until("another part", moved);
    std::thread::sleep(Duration::from_secs(1));
    let before = files.wait_for("item f040");
    for at in 0..5 {
        std::fs::write(files.home().join(format!("a{at}")), "").expect("written");
    }
    is_there(&files, "a4", true);
    assert_eq!(files.wait_for("item f040"), before);
}

/// A build or a download takes little of the time of a window that shows it, and nothing at all of
/// one that nobody sees. That one shows how it is as soon as it is seen again.
// Mutation checks: gather for no longer than at first; do not wait until it was seen.
#[test]
fn a_folder_that_never_rests_is_looked_at_now_and_then() {
    let compositor = Compositor::spawn();
    let mut files = Files::start(&compositor, ColorScheme::Dark, false, fill);
    std::thread::sleep(Duration::from_secs(2));
    let home = files.home();
    let rest = load(&files);
    let builds = Builds::in_folder(&home);
    std::thread::sleep(Duration::from_secs(3));
    let seen = load(&files);
    let id = compositor.snapshot().windows[0].id;
    compositor.send(DbCommand::Minimize(id, true));
    std::thread::sleep(Duration::from_secs(2));
    let hidden = load(&files);
    eprintln!("busy: {rest:.2} % at rest, {seen:.2} % seen, {hidden:.2} % not seen");
    assert!(hidden < 0.2, "{hidden:.2} % with nobody to see it");
    assert!(seen < 40.0, "{seen:.2} %");
    drop(builds);
    compositor.send(DbCommand::Minimize(id, false));
    let start = Instant::now();
    while load(&files) > 1.0 {
        assert!(start.elapsed() < LONG, "it goes on");
    }
    files.find(&compositor);
}

/// What was missed while nobody saw the window is there when it is seen, however much it was.
// Mutation check: go by the names that are left when some are lost.
#[test]
fn a_window_that_is_seen_again_shows_what_was_missed() {
    let compositor = Compositor::spawn();
    let files = Files::open(&compositor, ColorScheme::Dark, fill);
    files.wait_for("item notes.txt");
    std::thread::sleep(Duration::from_secs(1));
    let id = compositor.snapshot().windows[0].id;
    for (round, count) in [1, 20_000].into_iter().enumerate() {
        compositor.send(DbCommand::Minimize(id, true));
        std::thread::sleep(Duration::from_secs(1));
        for at in 0..count {
            let file = files.home().join(format!("passing {at}"));
            std::fs::write(&file, "").expect("written");
            std::fs::remove_file(&file).expect("removed");
        }
        let new = format!("0 new {round}");
        std::fs::write(files.home().join(&new), "").expect("written");
        compositor.send(DbCommand::Minimize(id, false));
        is_there(&files, &new.replace(' ', "%20"), true);
    }
}
