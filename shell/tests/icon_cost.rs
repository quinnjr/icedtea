//! What icons cost to show. Not a limit, numbers to look at: `--run-ignored
//! only --no-capture`, one process each, as only the first look at an icon is
//! a cold one.

use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use icedtea_shell::app_icon::IconWorker;
use icedtea_ui::css::value::Rgba;
use icedtea_ui::icons::desktop::AppIcons;
use icedtea_ui::icons::helper::{Helper, install};
use icedtea_ui::icons::{IconTheme, Palette};

mod support;
use support::TempDir;

/// The SVG icons of this machine, symbolic or not.
fn icons(symbolic: bool) -> Vec<PathBuf> {
    let mut from = vec![PathBuf::from("/usr/share/icons")];
    let mut found = Vec::new();
    while let Some(at) = from.pop() {
        for file in std::fs::read_dir(&at).into_iter().flatten().flatten() {
            let path = file.path();
            let name = path.to_string_lossy();
            if path.is_dir() {
                from.push(path);
            } else if name.ends_with(".svg") && name.ends_with("-symbolic.svg") == symbolic {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

const PALETTE: Palette = Palette::for_color(Rgba {
    r: 1.0,
    g: 1.0,
    b: 1.0,
    a: 1.0,
});

/// Make `home` one whose theme has `dirs` directories of `each` icons beside
/// those in `files`, each of which is an app's too.
fn settle_in(home: &Path, files: &[PathBuf], dirs: usize, each: usize) -> Vec<String> {
    let theme = home.join("icons/Large");
    let apps = home.join("applications");
    std::fs::create_dir_all(&apps).expect("a dir");
    std::fs::create_dir_all(theme.join("own")).expect("a dir");
    std::fs::write(theme.join("one.svg"), "<svg/>").expect("a file");
    let mut index = "[Icon Theme]\nName=Large\nInherits=hicolor\nDirectories=own".to_owned();
    let names: Vec<String> = (0..dirs).map(|n| format!("{}x{0}/d{n}", 16 + n)).collect();
    for name in &names {
        index += &format!(",{name}");
    }
    index += "\n\n[own]\nSize=16\nMinSize=1\nMaxSize=512\nType=Scalable\n";
    for (n, name) in names.iter().enumerate() {
        index += &format!("\n[{name}]\nSize={}\nType=Fixed\n", 16 + n);
        std::fs::create_dir_all(theme.join(name)).expect("a dir");
        for icon in 0..each {
            let to = theme.join(name).join(format!("other-{icon}.svg"));
            std::fs::hard_link(theme.join("one.svg"), to).expect("a link");
        }
    }
    std::fs::write(theme.join("index.theme"), index).expect("an index");
    std::fs::create_dir_all(home.join("gtk-4.0")).expect("a dir");
    let settings = "[Settings]\ngtk-icon-theme-name=Large\n";
    std::fs::write(home.join("gtk-4.0/settings.ini"), settings).expect("settings");
    let add = |(n, file): (usize, &PathBuf)| {
        let symbolic = file.to_string_lossy().ends_with("-symbolic.svg");
        let app = format!("app{n}{}", if symbolic { "-symbolic" } else { "" });
        std::fs::copy(file, theme.join(format!("own/{app}.svg"))).expect("copied");
        let entry = format!("[Desktop Entry]\nName={app}\nExec={app}\nIcon={app}\n");
        std::fs::write(apps.join(format!("{app}.desktop")), entry).expect("an entry");
        app
    };
    let all = files.iter().enumerate().map(add).collect();
    // SAFETY: before anything here has started a thread.
    unsafe {
        std::env::set_var("HOME", home);
        std::env::set_var("XDG_DATA_HOME", home);
        std::env::set_var("XDG_CONFIG_HOME", home);
        std::env::set_var("XDG_DATA_DIRS", home.join("none"));
    }
    install(Helper::new(env!("CARGO_BIN_EXE_icedtea-shell")));
    all
}

fn the_menu(dirs: usize, each: usize) {
    let home = TempDir::new("icon-cost");
    let mut files = icons(false);
    files.truncate(120);
    let apps = settle_in(home.path(), &files, dirs, each);
    let worker = IconWorker::new(AppIcons::from_env);
    let (tx, answers) = channel();
    let client = worker.client(move |found| {
        let _ = tx.send(found);
    });
    for open in ["cold", "warm", "warm"] {
        let began = Instant::now();
        client.ask(apps.clone(), true);
        let next = || {
            let answer = answers.recv_timeout(Duration::from_secs(60));
            answer.expect("found")
        };
        let mut answer = next();
        let first = began.elapsed();
        while !answer.is_last() {
            answer = next();
        }
        let found = began.elapsed();
        // Each opening has a theme of its own.
        let began = Instant::now();
        let mut painter = IconTheme::from_env();
        for (size, apps) in [(24, &apps[..]), (32, &apps[..12.min(apps.len())])] {
            for app in apps {
                let image = painter.render(app, size, 1, false, &PALETTE);
                assert!(image.is_some(), "{app}");
            }
        }
        let painted = began.elapsed();
        eprintln!(
            "{} apps, {dirs} dirs of {each}, {open}: first answer in {first:.1?}, \
             all in {found:.1?}, painted in {painted:.1?}",
            apps.len()
        );
    }
}

#[test]
#[ignore = "a measurement"]
fn what_the_menus_icons_cost() {
    the_menu(0, 0);
}

#[test]
#[ignore = "a measurement"]
fn what_the_menus_icons_cost_with_a_large_theme() {
    the_menu(120, 300);
}

/// A window like Settings': a few of the theme's symbolic icons, and no worker.
#[test]
#[ignore = "a measurement"]
fn what_a_windows_icons_cost_with_a_large_theme() {
    let home = TempDir::new("icon-cost");
    let mut files = icons(true);
    files.truncate(20);
    let names = settle_in(home.path(), &files, 120, 300);
    let (tx, news) = channel();
    let mut theme = IconTheme::from_env();
    theme.on_change(move || {
        let _ = tx.send(());
    });
    let began = Instant::now();
    let (mut frames, mut worst) = (0, Duration::ZERO);
    loop {
        let frame = Instant::now();
        let there = names
            .iter()
            .filter(|name| theme.render(name, 16, 1, true, &PALETTE).is_some())
            .count();
        worst = worst.max(frame.elapsed());
        frames += 1;
        if there == names.len() {
            break;
        }
        news.recv_timeout(Duration::from_secs(60)).expect("news");
    }
    let all = began.elapsed();
    eprintln!(
        "{} icons in {all:.1?}, {frames} frames, the slowest {worst:.1?}",
        names.len()
    );
    let began = Instant::now();
    for shade in 0..100_u8 {
        let palette = Palette::for_color(Rgba {
            r: f32::from(shade) / 100.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        });
        for name in &names {
            assert!(theme.render(name, 16, 1, true, &palette).is_some());
        }
    }
    eprintln!("another colour for all: {:.1?}", began.elapsed() / 100);
}
