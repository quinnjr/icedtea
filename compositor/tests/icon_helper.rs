//! Icons made to harm whoever decodes them, under a running compositor: it
//! goes on drawing frames, and the other windows have their icons.
//!
//! Each test installs the helper, and the environment, of its whole process,
//! so each is run in one of its own (as nextest does).

#[path = "../../icons/tests/support/hostile.rs"]
mod hostile;
#[path = "../../icons/tests/support/late.rs"]
mod late;

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use icedtea_harness::{Compositor, ScreencopyClient, TestClient};
use icedtea_icons::helper::{self, Helper, install};
use late::{Fault, Late};

/// The longest a frame may take on a loaded machine. A compositor that waited
/// for a helper would take the second or more that helpers here have.
const FRAME: Duration = Duration::from_millis(700);

const GREEN: &str = r##"<rect width="16" height="16" fill="#00a000"/>"##;

/// Make `dir` the home of apps called `app0`, `app1` and so on, with one of
/// `icons` each, and of a theme that has a green generic icon.
fn install_apps(dir: &Path, icons: &[PathBuf]) {
    let theme = dir.join("icons/hicolor");
    let mimetypes = theme.join("scalable/mimetypes");
    std::fs::create_dir_all(&mimetypes).expect("a theme");
    std::fs::write(
        theme.join("index.theme"),
        "[Icon Theme]\nName=hicolor\nDirectories=scalable/mimetypes\n\n\
         [scalable/mimetypes]\nSize=16\nMinSize=1\nMaxSize=512\nType=Scalable\n",
    )
    .expect("an index");
    let generic = mimetypes.join("application-x-executable.svg");
    std::fs::write(generic, hostile::svg(GREEN)).expect("written");
    let apps = dir.join("applications");
    std::fs::create_dir_all(&apps).expect("a dir");
    for (n, icon) in icons.iter().enumerate() {
        std::fs::write(
            apps.join(format!("app{n}.desktop")),
            format!(
                "[Desktop Entry]\nName=App\nExec=app\nIcon={}\n",
                icon.display()
            ),
        )
        .expect("an entry");
    }
    // SAFETY: before anything here has started a thread.
    unsafe {
        std::env::set_var("HOME", dir);
        std::env::set_var("XDG_DATA_HOME", dir);
        std::env::set_var("XDG_DATA_DIRS", dir.join("none"));
        std::env::set_var("XDG_CONFIG_HOME", dir.join("none"));
    }
}

/// Open a window of each app, the last on top, and capture frames until that
/// has an icon of this `colour`.
fn frames_go_on_until_the_last_has_its_icon(apps: usize, colour: [u8; 3]) {
    let compositor = Compositor::spawn();
    let mut screen = ScreencopyClient::spawn(&compositor.socket);
    let mut worst = Duration::ZERO;
    let mut capture = |screen: &mut ScreencopyClient| {
        let began = Instant::now();
        let frame = screen.capture();
        let took = began.elapsed();
        assert!(took < FRAME, "a frame took {took:?}");
        worst = worst.max(took);
        frame
    };
    let mut windows = Vec::new();
    for n in 0..apps {
        let app = format!("app{n}");
        windows.push(TestClient::map_decorated_toplevel(
            &compositor.socket,
            &app,
            "",
        ));
        capture(&mut screen);
    }
    let last = format!("app{}", apps - 1);
    let began = Instant::now();
    let mut frames = 0;
    loop {
        let frame = capture(&mut screen);
        frames += 1;
        let snapshot = compositor.snapshot();
        let window = snapshot.windows.iter().find(|w| w.app_id == last);
        let at = window.expect("the last window").geometry;
        let (x, y) = (at.x + 16, at.y + 14);
        let pixel = frame.rgb(x as usize, y as usize);
        if pixel == colour {
            break;
        }
        assert!(
            began.elapsed() < Duration::from_secs(120),
            "the last window has {pixel:?} at {x},{y}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    eprintln!(
        "{frames} frames in {:.1?}, the slowest {worst:.1?}",
        began.elapsed()
    );
    assert!(compositor.snapshot().windows.len() == apps, "all are there");
}

/// The compositor's own binary as the helper, over every hostile file there is.
///
/// Mutation check: do not install a helper, and the process is gone.
#[test]
fn hostile_icons_do_not_stop_the_compositor() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut icons = hostile::files(dir.path());
    let good = dir.path().join("good.svg");
    std::fs::write(&good, hostile::svg(hostile::RED)).expect("written");
    icons.push(good);
    install_apps(dir.path(), &icons);
    install(Helper::new(env!("CARGO_BIN_EXE_icedtea-compositor")));
    frames_go_on_until_the_last_has_its_icon(icons.len(), [255, 0, 0]);
}

/// Helpers that hang, crash, take all the memory or write garbage.
#[test]
fn misbehaving_helpers_do_not_stop_the_compositor() {
    let dir = tempfile::tempdir().expect("tempdir");
    let script = dir.path().join("helper");
    let bytes = 16 * 16 * 4;
    std::fs::write(
        &script,
        format!(
            "#!/bin/bash\ncase $(tr -d '\\0') in\n\
             *hangs.png) exec sleep 60;;\n\
             *spins.png) while :; do :; done;;\n\
             *crashes.png) kill -SEGV $$;;\n\
             *eats.png) exec tail /dev/zero;;\n\
             *garbage.png) exec cat /dev/urandom;;\n\
             *short.png) echo no;;\n\
             *good.png) printf '\\3\\1\\0\\0\\0\\0\\0\\0\\0'\n\
             head -c {bytes} /dev/zero | tr '\\0' '\\377';;\nesac\n"
        ),
    )
    .expect("written");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("executable");
    let names = [
        "hangs", "spins", "crashes", "eats", "garbage", "short", "good",
    ];
    let icons = names.map(|name| {
        let file = dir.path().join(format!("{name}.png"));
        std::fs::write(&file, "").expect("written");
        file
    });
    install_apps(dir.path(), &icons);
    install(Helper::new(script));
    frames_go_on_until_the_last_has_its_icon(icons.len(), [255; 3]);
}

/// A title bar whose app's icon is late has a stand-in, and the icon as soon as
/// there is one, though nothing else happens.
fn a_late_icon_comes_by_itself(fault: Fault) {
    let dir = tempfile::tempdir().expect("tempdir");
    let late = Late::install(dir.path(), fault, "late-app", &[]);
    let compositor = Compositor::spawn();
    let mut screen = ScreencopyClient::spawn(&compositor.socket);
    let _window = TestClient::map_decorated_toplevel(&compositor.socket, "late-app", "");
    let mut shown = || {
        let began = Instant::now();
        let frame = screen.capture();
        let took = began.elapsed();
        assert!(took < FRAME, "a frame took {took:?}");
        let at = compositor.snapshot().windows[0].geometry;
        frame.rgb((at.x + 16) as usize, (at.y + 14) as usize)
    };
    // Well into the second try.
    let end = Instant::now() + Duration::from_secs(3);
    while Instant::now() < end {
        assert_ne!(shown(), late::COLOUR, "no helper has drawn anything");
        std::thread::sleep(Duration::from_millis(5));
    }
    late.is_well();
    let end = Instant::now() + Duration::from_secs(40);
    while shown() != late::COLOUR {
        assert!(Instant::now() < end, "the icon never came");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Mutation check: have the worker forget what it was asked, or not hear when
/// an icon comes.
#[test]
fn a_title_bar_has_its_icon_after_slow_helpers() {
    a_late_icon_comes_by_itself(Fault::Slow);
}

#[test]
fn a_title_bar_has_its_icon_after_killed_helpers() {
    a_late_icon_comes_by_itself(Fault::Killed);
}

#[test]
fn a_title_bar_has_its_icon_after_helpers_that_did_not_start() {
    a_late_icon_comes_by_itself(Fault::Refused);
}
