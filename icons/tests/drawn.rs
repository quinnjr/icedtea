//! What whoever paints an icon sees of it while helpers are slow, hang, are
//! killed or cannot be started: stand-ins again, as in `helper.rs`.
//!
//! The helper is the whole process's, and so are the icons: every test here
//! has the same helper, and icons of its own.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use icedtea_icons::desktop::{AppIcon, AppIcons, Found, GENERIC_APP_ICON};
use icedtea_icons::helper::{Helper, install};
use icedtea_icons::{IconTheme, Palette, Rgba};

/// The most a look at an icon may take on a loaded machine. One that waited for
/// a helper that hangs would take twice that.
const LOOK: Duration = Duration::from_millis(250);
const AGES: Duration = Duration::from_secs(30);

/// Draws in white what its icon's name says. `ready` next to it is there once
/// the machine is well again.
const SCRIPT: &str = r#"#!/bin/bash
# A size is 16 bytes, and there are two before the first.
request=$(tail -c +2 | od -An -v -tu1 | tr -s '\n ' ' ')
set -- $request
count=$1; shift
sizes=()
for ((n = 0; n < count; n++)); do
    sizes+=($((($1 + $2 * 256) * $5)))
    shift 16
done
path=$(printf "$(printf '\\x%x' "$@")")
name=${path##*/}
dir=${path%/*}
exec 3>/dev/null
mkdir "$dir/log.$name.$$"
mkdir "$dir/theme.$ICEDTEA_ICON_THEME.$$"
[ -e "$dir/ready" ] || case $name in
    slow*) exec sleep 60;;
    killed*) kill -KILL $$;;
    # The disk has to read it first.
    cold*) mkdir "$dir/$name.read" && exec sleep 60;;
esac
for side in "${sizes[@]}"; do
    case $name in
        never*) printf '\2\0\0\0\0\0\0\0\0';;
        # Its first color, all over.
        *symbolic*)
            printf '\4\1\0\0\0\0\0\0\0'
            for ((n = 0; n < side * side; n++)); do printf '\377\0\0\0\0\0\0\377'; done;;
        *)
            printf '\3\1\0\0\0\0\0\0\0'
            head -c $((side * side * 4)) /dev/zero | tr '\0' '\377';;
    esac
    [ -e "$dir/ready" ] || case $name in half*) kill -KILL $$;; esac
done
"#;

/// The program that every test here has for a helper.
static PROGRAM: LazyLock<(tempfile::TempDir, PathBuf)> = LazyLock::new(|| {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("helper");
    std::fs::write(&path, SCRIPT).expect("written");
    may_run(&path, true);
    install(Helper::new(&path));
    (dir, path)
});

fn may_run(program: &Path, may: bool) {
    let mode = if may { 0o755 } else { 0o644 };
    let mode = std::fs::Permissions::from_mode(mode);
    std::fs::set_permissions(program, mode).expect("a mode");
}

/// One test at a time: there is one helper, and so many at once.
fn alone() -> MutexGuard<'static, ()> {
    static ALONE: Mutex<()> = Mutex::new(());
    LazyLock::force(&PROGRAM);
    ALONE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn colour(r: f32, g: f32, b: f32) -> Palette {
    Palette::for_color(Rgba { r, g, b, a: 1.0 })
}

/// A theme as a program has it, and what it is woken by.
fn painter() -> (IconTheme, Receiver<()>) {
    let (tx, rx) = channel();
    let mut theme = IconTheme::from_env();
    theme.on_change(move || {
        let _ = tx.send(());
    });
    (theme, rx)
}

/// Paint the icon at `path`: how many pixels a side it has.
fn paint(theme: &mut IconTheme, path: &Path, size: u32, scale: u32) -> Option<i32> {
    let began = Instant::now();
    let image = theme.render_path(path.into(), size, scale, false, &colour(1.0, 1.0, 1.0));
    let took = began.elapsed();
    assert!(took < LOOK, "{} took {took:?}", path.display());
    image.map(|image| image.width())
}

/// How often a helper was started for `name`.
fn started(dir: &Path, name: &str) -> usize {
    let logs = std::fs::read_dir(dir).expect("a dir").flatten();
    let name = format!("log.{name}.");
    logs.filter(|log| log.file_name().to_string_lossy().starts_with(&name))
        .count()
}

/// Paint `path` whenever there is news, and only then, until it is `side` large.
fn paint_until(theme: &mut IconTheme, news: &Receiver<()>, path: &Path, side: i32) {
    let end = Instant::now() + AGES;
    while paint(theme, path, 24, side as u32 / 24) != Some(side) {
        let left = end.saturating_duration_since(Instant::now());
        news.recv_timeout(left).expect("the icon");
    }
}

/// Once another theme is chosen, whoever shows an icon hears of it, and has it from helpers that
/// know.
// Mutation checks: tell nobody; tell of the same one again; do not tell the helper; draw nothing
// anew; have a listing of the old one be good for the new one.
#[test]
fn another_theme_is_drawn_at_once() {
    let _alone = alone();
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("ready"), "").expect("a file");
    let path = dir.path().join("plain.png");
    let (mut theme, news) = painter();
    paint_until(&mut theme, &news, &path, 24);
    let themes = || {
        let logs = std::fs::read_dir(dir.path()).expect("a dir").flatten();
        let names = logs.filter_map(|log| {
            let name = log.file_name().into_string().ok()?;
            Some(name.strip_prefix("theme.")?.split_once('.')?.0.to_owned())
        });
        let mut all: Vec<String> = names.collect();
        all.sort();
        all
    };
    assert_eq!(themes(), [""]);
    while news.try_recv().is_ok() {}
    let listing = theme.listing();
    assert!(!listing.is_stale());
    icedtea_icons::choose_theme(Some("Pretty"));
    news.recv_timeout(Duration::ZERO).expect("it is told");
    assert!(listing.is_stale() && !theme.listing().is_stale());
    // What there was stays until then.
    assert_eq!(paint(&mut theme, &path, 24, 1), Some(24));
    let end = Instant::now() + AGES;
    while themes() != ["", "Pretty"] {
        assert!(Instant::now() < end, "{:?}", themes());
        std::thread::sleep(Duration::from_millis(10));
    }
    while news.try_recv().is_ok() {}
    icedtea_icons::choose_theme(Some("Pretty"));
    assert!(news.try_recv().is_err(), "that is nothing new");
    icedtea_icons::choose_theme(None);
}

/// Whatever becomes of the first helper, no paint waits, and the icon is there
/// afterwards though nobody asks again.
///
/// Mutation check: take a helper that was killed for one that got to its end;
/// or do not try again; or do not tell who looked; or say that all are drawn while one waits for
/// the next try.
#[test]
fn an_icon_that_was_late_comes_by_itself() {
    let _alone = alone();
    for name in ["slow", "killed", "half"] {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(name);
        let (mut theme, news) = painter();
        assert_eq!(paint(&mut theme, &path, 24, 1), None);
        news.recv_timeout(AGES).expect("the first try is over");
        // Frames go on in the meantime.
        for _ in 0..50 {
            let drawn = paint(&mut theme, &path, 24, 1);
            assert_eq!(drawn.is_some(), name == "half", "{name}");
            // Of `half` the size that is asked for is there.
            assert_eq!(icedtea_icons::all_drawn(), name == "half", "{name}");
            std::thread::sleep(Duration::from_millis(2));
        }
        std::fs::write(dir.path().join("ready"), "").expect("written");
        paint_until(&mut theme, &news, &path, 24);
        // The last word is "yes": nothing is owed any more.
        std::thread::sleep(Duration::from_millis(1500));
        assert!(started(dir.path(), name) <= 3, "{name}");
        assert!(icedtea_icons::all_drawn(), "{name}");
    }
}

/// The first try is too short for a cold disk. What it has read by then is there for the next,
/// which does not let the user look at a hole for long.
// Mutation check: wait a second before it.
#[test]
fn an_icon_from_a_cold_disk_is_not_waited_for_twice() {
    let _alone = alone();
    let dir = tempfile::tempdir().expect("tempdir");
    // The machine may have other things to do: once is enough.
    let mut waited = (0..5).map(|n| {
        let path = dir.path().join(format!("cold{n}"));
        let (mut theme, news) = painter();
        assert_eq!(paint(&mut theme, &path, 24, 1), None);
        news.recv_timeout(AGES).expect("the first try is over");
        let began = Instant::now();
        paint_until(&mut theme, &news, &path, 24);
        assert_eq!(started(dir.path(), &format!("cold{n}")), 2);
        began.elapsed()
    });
    assert!(waited.any(|waited| waited < Duration::from_millis(700)));
}

/// The same when no helper can be started.
// Mutation check: take that for the last word.
#[test]
fn an_icon_comes_once_helpers_start_again() {
    let _alone = alone();
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("good");
    let (mut theme, news) = painter();
    may_run(&PROGRAM.1, false);
    assert_eq!(paint(&mut theme, &path, 24, 1), None);
    news.recv_timeout(AGES).expect("the first try is over");
    assert_eq!(paint(&mut theme, &path, 24, 1), None);
    may_run(&PROGRAM.1, true);
    paint_until(&mut theme, &news, &path, 24);
}

/// A symbolic icon is drawn once, however many colours it is painted in.
///
/// Mutation check: put the palette into what an icon is asked for by.
#[test]
fn a_new_colour_starts_no_helper() {
    let _alone = alone();
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("good-symbolic");
    let (mut theme, news) = painter();
    paint_until(&mut theme, &news, &path, 24);
    for step in 0_u8..=255 {
        let shade = f32::from(step) / 255.0;
        let palette = colour(shade, 0.0, 1.0);
        let image = theme.render_path(path.clone(), 24, 1, false, &palette);
        let pixels = icedtea_icons::render::premultiplied_rgba(&image.expect("at once"));
        assert_eq!(pixels.expect("pixels")[..4], [step, 0, 255, 255]);
    }
    assert_eq!(started(dir.path(), "good-symbolic"), 1);
}

/// On another output the picture there is stands in until the right one comes.
///
/// Mutation check: do not ask for a size while there is another.
#[test]
fn a_new_scale_has_the_old_picture_first() {
    let _alone = alone();
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("good");
    let (mut theme, news) = painter();
    paint_until(&mut theme, &news, &path, 24);
    assert_eq!(paint(&mut theme, &path, 24, 2), Some(24));
    paint_until(&mut theme, &news, &path, 48);
    assert_eq!(paint(&mut theme, &path, 24, 1), Some(24));
}

/// What a helper drew before it was ended is not drawn again, and one that says
/// there is nothing is not asked again.
///
/// Mutation check: throw away the pieces of a helper that was killed; or try
/// again what a helper had the last word on.
#[test]
fn only_what_is_missing_is_tried_again() {
    let _alone = alone();
    let dir = tempfile::tempdir().expect("tempdir");
    let (mut theme, news) = painter();
    let never = dir.path().join("never");
    assert_eq!(paint(&mut theme, &never, 24, 1), None);
    news.recv_timeout(AGES).expect("an answer");
    for _ in 0..20 {
        assert_eq!(paint(&mut theme, &never, 24, 1), None);
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(started(dir.path(), "never"), 1);
}

/// As many icons on a dead mount as there may be helpers, and more, hold up the
/// others for one short try, and not again when they are tried again.
///
/// Mutation check: let every thread have an icon that was tried before; or
/// give the first try as long as the last.
#[test]
fn a_dead_mount_holds_up_no_other_icon() {
    let _alone = alone();
    let dir = tempfile::tempdir().expect("tempdir");
    let (mut theme, news) = painter();
    let dead: Vec<PathBuf> = (0..12)
        .map(|n| dir.path().join(format!("slow{n}")))
        .collect();
    for path in &dead {
        assert_eq!(paint(&mut theme, path, 24, 1), None);
    }
    let good = |theme: &mut IconTheme, name: &str| {
        let began = Instant::now();
        paint_until(theme, &news, &dir.path().join(name), 24);
        began.elapsed()
    };
    let took = good(&mut theme, "good0");
    assert!(took < Duration::from_secs(5), "{took:?}");
    // By now those are tried again, for two seconds each.
    std::thread::sleep(Duration::from_millis(1500));
    for path in &dead {
        assert_eq!(paint(&mut theme, path, 24, 1), None);
    }
    std::thread::sleep(Duration::from_millis(200));
    let took = good(&mut theme, "good1");
    assert!(took < Duration::from_millis(1200), "{took:?}");
}

/// The same for who looks for an app's icon: it is told that there is none yet,
/// never that it is another, and hears when there is.
///
/// Mutation check: go on to the next candidate while the first is late.
#[test]
fn an_app_has_no_other_icon_while_its_own_is_late() {
    let _alone = alone();
    let dir = tempfile::tempdir().expect("tempdir");
    for name in ["slow", "good", "never"] {
        let icon = dir.path().join(name);
        std::fs::write(
            dir.path().join(format!("{name}.desktop")),
            format!("[Desktop Entry]\nName={name}\nIcon={}\n", icon.display()),
        )
        .expect("an entry");
    }
    let (theme, news) = painter();
    let mut icons = AppIcons::new(vec![dir.path().into()], theme);
    let own = |name: &str| Found::Icon(AppIcon::Path(dir.path().join(name)));
    let generic = Found::Icon(AppIcon::Named(GENERIC_APP_ICON.into()));
    let sizes = [16, 24];
    for (name, first, last) in [
        ("good", Found::Soon, own("good")),
        ("never", Found::Soon, generic),
        ("slow", Found::Soon, Found::Late),
    ] {
        assert_eq!(icons.find(name, &sizes), first, "{name}");
        news.recv_timeout(AGES).expect("an answer");
        assert_eq!(icons.find(name, &sizes), last, "{name}");
    }
    std::fs::write(dir.path().join("ready"), "").expect("written");
    while icons.find("slow", &sizes) != own("slow") {
        news.recv_timeout(AGES).expect("an answer");
    }
    // Both sizes are there for who shows it.
    let (mut other, _) = painter();
    for size in [16, 24] {
        let side = paint(&mut other, &dir.path().join("slow"), size, 1);
        assert_eq!(side, Some(size as i32));
    }
    // A helper that has nothing new to say is asked again, and only that.
    std::thread::sleep(Duration::from_millis(1100));
    let before = started(dir.path(), "good");
    icons.refresh();
    assert_eq!(icons.find("good", &sizes), own("good"));
    let end = Instant::now() + AGES;
    while started(dir.path(), "good") == before {
        assert!(Instant::now() < end, "it is looked at again");
        std::thread::sleep(Duration::from_millis(5));
    }
}
