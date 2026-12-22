//! What the icons of the Start menu cost to show. Not a limit, numbers to look
//! at: `--run-ignored only --no-capture`.

use std::path::Path;
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use icedtea_shell::app_icon::IconWorker;
use icedtea_ui::css::value::Rgba;
use icedtea_ui::icons::desktop::AppIcons;
use icedtea_ui::icons::{IconTheme, Palette};

mod support;
use support::TempDir;

/// Every full-colour SVG icon this machine has, as the icon of an app each.
fn install(dir: &Path) -> Vec<String> {
    let icons = dir.join("hicolor/scalable/apps");
    std::fs::create_dir_all(&icons).expect("a theme");
    std::fs::write(
        dir.join("hicolor/index.theme"),
        "[Icon Theme]\nName=hicolor\nDirectories=scalable/apps\n\n\
         [scalable/apps]\nSize=16\nMinSize=1\nMaxSize=512\nType=Scalable\n",
    )
    .expect("an index");
    let mut from = vec![std::path::PathBuf::from("/usr/share/icons")];
    let mut apps = Vec::new();
    while let Some(at) = from.pop() {
        let Ok(files) = std::fs::read_dir(&at) else {
            continue;
        };
        let mut files: Vec<_> = files.flatten().map(|file| file.path()).collect();
        files.sort();
        for file in files {
            let name = file.to_string_lossy().into_owned();
            if file.is_dir() {
                from.push(file);
            } else if name.ends_with(".svg") && !name.contains("symbolic") && apps.len() < 120 {
                let app = format!("app{}", apps.len());
                std::fs::copy(&file, icons.join(format!("{app}.svg"))).expect("copied");
                std::fs::write(
                    dir.join(format!("{app}.desktop")),
                    format!("[Desktop Entry]\nName={app}\nExec={app}\nIcon={app}\n"),
                )
                .expect("an entry");
                apps.push(app);
            }
        }
    }
    apps
}

#[test]
#[ignore = "a measurement"]
fn what_the_menus_icons_cost() {
    icedtea_ui::icons::helper::install(icedtea_ui::icons::helper::Helper::new(env!(
        "CARGO_BIN_EXE_icedtea-shell"
    )));
    let dir = TempDir::new("icon-cost");
    let apps = install(dir.path());
    let theme = |dir: &Path| IconTheme::with_name_and_roots("hicolor", vec![dir.to_owned()]);
    let palette = Palette::for_color(Rgba {
        r: 1.0,
        g: 1.0,
        b: 1.0,
        a: 1.0,
    });
    for round in 0..5 {
        // A new session each: nothing is known yet.
        if round > 0 {
            for app in &apps {
                let file = dir.path().join(format!("hicolor/scalable/apps/{app}.svg"));
                let bytes = std::fs::read(&file).expect("read");
                std::fs::write(&file, bytes).expect("a new time");
            }
        }
        let from = dir.path().to_path_buf();
        let worker = IconWorker::new(move || AppIcons::new(vec![from.clone()], theme(&from)));
        let (tx, answers) = channel();
        let client = worker.client(move |found| {
            let _ = tx.send(found);
        });
        for open in ["cold", "warm"] {
            let began = Instant::now();
            client.ask(apps.clone(), true);
            let next = || {
                answers
                    .recv_timeout(Duration::from_secs(60))
                    .expect("found")
            };
            let mut answer = next();
            let first = began.elapsed();
            while !answer.is_last() {
                answer = next();
            }
            let found = began.elapsed();
            // Each opening has a theme of its own.
            let began = Instant::now();
            let mut painter = theme(dir.path());
            for app in &apps {
                assert!(
                    painter.render_named(app, 24, 1, false, &palette).is_some(),
                    "{app}"
                );
            }
            for app in &apps[..12] {
                assert!(painter.render_named(app, 32, 1, false, &palette).is_some());
            }
            let painted = began.elapsed();
            eprintln!(
                "{} apps, {open}: found in {first:.1?}, all in {found:.1?}, painted in {painted:.1?}",
                apps.len()
            );
        }
    }
}
