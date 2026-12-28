//! The images on notification cards: what an app's names for one stand for, and
//! the turns that apps take. That a helper is over by its deadline whatever the
//! file does is in `icon_helper.rs`.

use std::path::Path;
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use icedtea_contract::{Icon, Pixels};
use icedtea_shell::notif_client::test_key;
use icedtea_shell::notif_icons::{IconJob, IconLoader, LoadedIcon, job_for};
use icedtea_ui::icons::helper::{End, Helper, Piece};
use icedtea_ui::icons::{Palette, Picture};
use icedtea_ui::scale::Scale;

#[path = "../../icons/tests/support/hostile.rs"]
#[allow(dead_code)]
mod hostile;
mod support;
use support::TempDir;

/// How soon what does not wait is done, and what a loaded machine may add.
const DEADLINE: Duration = Duration::from_millis(500);
const SLACK: Duration = Duration::from_millis(1500);

/// 20 px at scale 2.
const SIDE: u32 = 40;

fn shell() -> Helper {
    Helper::new(env!("CARGO_BIN_EXE_icedtea-shell"))
}

/// Draw `name`, however long that takes a loaded machine.
fn draw(name: &str) -> Option<Picture> {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut drawing = shell().draw(&job_for(name, Scale::whole(2)), deadline);
    assert_eq!(drawing.end, End::Finished, "{name}");
    match drawing.pieces.pop() {
        Some(Piece::Picture { picture, .. }) => Some(picture),
        _ => None,
    }
}

/// A program that runs `script`.
fn stand_in(dir: &Path, name: &str, script: &str) -> Helper {
    use std::os::unix::fs::PermissionsExt as _;
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/bash\n{script}\n")).expect("written");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("executable");
    Helper::new(path)
}

/// This process's open descriptors, and its children.
fn left_behind() -> (usize, String) {
    let fds = std::fs::read_dir("/proc/self/fd").expect("/proc").count();
    let tasks = std::fs::read_dir("/proc/self/task").expect("/proc");
    let children = tasks
        .flatten()
        .filter_map(|task| std::fs::read_to_string(task.path().join("children")).ok())
        .collect();
    (fds, children)
}

fn is_red(picture: Option<Picture>) -> bool {
    let palette = Palette::for_color(icedtea_ui::css::value::Rgba {
        r: 1.0,
        g: 0.0,
        b: 0.0,
        a: 1.0,
    });
    picture.is_some_and(|p| {
        let pixels = p.coloured(&palette);
        p.side() == SIDE as i32
            && pixels
                .as_chunks()
                .0
                .iter()
                .all(|px| *px == [255, 0, 0, 255])
    })
}

#[test]
fn an_image_file_is_drawn_into_its_box() {
    let dir = TempDir::new("icons-good");
    let write = |name: &str, bytes: &[u8]| {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).expect("written");
        path.to_string_lossy().into_owned()
    };
    let file = write("an app.SVG", &hostile::svg(hostile::RED));
    assert!(is_red(draw(&file)));
    let uri = format!("file://{}", file.replace(' ', "%20"));
    assert!(is_red(draw(&uri)));
    // The document's own size, not the box's.
    let sized = r##"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><rect width="8" height="8" fill="#ff0000"/></svg>"##;
    assert!(is_red(draw(&write("sized.svg", sized.as_bytes()))));
    // Mutation check: take one with nothing to see in it.
    let empty = write("empty.svg", &hostile::svg("<g/>"));
    for name in [
        &empty,
        "/no/such.png",
        "icedtea-no-such-icon",
        "../escape",
        "",
    ] {
        assert!(draw(name).is_none(), "{name}");
    }
}

/// A name that only a symbolic icon has gets that one, and one that no icon has
/// gets none, whatever the theme has for a missing one. The apps' own icons are
/// drawn as ever.
///
/// Mutation check: leave out the second name in `draw_named`, or the first.
#[test]
fn a_symbolic_icon_stands_in_for_the_one_there_is_not() {
    let dir = TempDir::new("icons-theme");
    let theme = dir.path().join("icons/hicolor");
    std::fs::create_dir_all(theme.join("16x16")).expect("made");
    let index = "[Icon Theme]\nName=h\nDirectories=16x16\n[16x16]\nSize=16\nType=Scalable\n";
    std::fs::write(theme.join("index.theme"), index).expect("written");
    let red = hostile::svg(hostile::RED);
    for name in ["only-symbolic", "both-symbolic", "both", "image-missing"] {
        let file = theme.join(format!("16x16/{name}.svg"));
        std::fs::write(file, &red).expect("written");
    }
    // SAFETY: nothing else in this process reads or writes the environment: each
    // test has one of its own.
    unsafe {
        std::env::set_var("XDG_DATA_HOME", dir.path());
        std::env::set_var("XDG_DATA_DIRS", "/nonexistent");
        std::env::set_var("HOME", dir.path());
    }
    let is_symbolic = |name| draw(name).map(|picture| picture.is_symbolic());
    assert_eq!(is_symbolic("only"), Some(true));
    assert!(is_red(draw("only")));
    assert_eq!(is_symbolic("both"), Some(false));
    assert_eq!(is_symbolic("neither"), None);
    let mut app = job_for("only", Scale::whole(2));
    app.icon = "both".into();
    let drawing = shell().draw(&app, Instant::now() + Duration::from_secs(20));
    assert!(matches!(drawing.pieces[..], [Piece::Picture { .. }]));
}

fn loader(helper: Helper) -> (IconLoader, Receiver<LoadedIcon>) {
    let (tx, rx) = channel();
    let tx = Mutex::new(tx);
    let loader = IconLoader::new(helper, move |icon| {
        let _ = tx.lock().map(|tx| tx.send(icon));
    });
    (loader, rx)
}

fn job(app: &str, id: u32, names: &[&str]) -> IconJob {
    IconJob {
        key: test_key(id),
        scale: Scale::whole(2),
        app: app.into(),
        icon: Icon {
            names: names.iter().map(ToString::to_string).collect(),
            pixels: Pixels::new(1, 1, vec![9; 4]),
        },
    }
}

/// Mutation check: have `Queue::take` give one app both places, or `want` wait
/// for a helper; or `Shared::load` leave the names, or the pixels, untried, or
/// not say that one was late.
#[test]
fn an_app_whose_icons_hang_holds_up_only_its_own() {
    let dir = TempDir::new("icons-fair");
    let before = left_behind();
    let script = format!(
        r"case $(tr -d '\0') in *second*) touch $0.second; exec sleep 60;; *hang*) exec sleep 60;; *good*) printf '\3\1\0\0\0\0\0\0\0'; exec head -c {} /dev/zero;; *) printf '\2\0\0\0\0\0\0\0\0';; esac",
        SIDE * SIDE * 4
    );
    let (loader, done) = loader(stand_in(dir.path(), "fair", &script));
    let hog = |id| job("hog", id, &["/hang/1", "/hang/2", "/hang/3"]);
    let began = Instant::now();
    loader.want(vec![
        hog(1),
        job("hog", 2, &["/second"]),
        hog(3),
        job("chat", 4, &["/bad", "/good"]),
        job("mail", 5, &["/bad"]),
    ]);
    assert!(began.elapsed() < DEADLINE, "it does not wait");
    let next = || done.recv_timeout(Duration::from_secs(20)).expect("done");
    let width = |icon: LoadedIcon| {
        let width = icon.image.map(|image| image.width());
        (icon.key.id, width, icon.late)
    };
    let second = (4, Some(SIDE as i32), false);
    assert_eq!(width(next()), second, "its second name");
    assert_eq!(width(next()), (5, Some(1), false), "the pixels behind it");
    // The first of the hog's gives up after three seconds for all its names.
    assert_eq!(width(next()), (1, Some(1), true));
    assert!(began.elapsed() < Duration::from_secs(3) + SLACK);
    // What is no longer wanted is not begun. (The one that is has a single
    // name, and time left when that is late. It begins only after the answer
    // for the first.)
    let second = dir.path().join("fair.second");
    let begun = Instant::now() + Duration::from_secs(20);
    while !second.exists() && Instant::now() < begun {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(second.exists(), "the second of the hog's begins");
    loader.want(Vec::new());
    assert_eq!(width(next()), (2, Some(1), true));
    let more = done.recv_timeout(Duration::from_millis(300));
    assert!(more.is_err(), "3 was called off");
    drop(loader);
    let gone = Instant::now() + Duration::from_secs(5);
    while left_behind() != before && Instant::now() < gone {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(left_behind(), before);
}
