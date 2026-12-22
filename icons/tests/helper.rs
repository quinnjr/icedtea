//! Helpers that do what no file here can make one do: stand-ins, each a script.
//! Whatever happens, it is over by its deadline, and no process or descriptor
//! stays behind. The real ones are tested with the programs they are part of
//! (`compositor/tests/icon_helper.rs`, `shell/tests/icon_helper.rs`).

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use icedtea_icons::desktop::{AppIcon, AppIcons, GENERIC_APP_ICON};
use icedtea_icons::helper::{Helper, Job, NoImage, install};
use icedtea_icons::{IconTheme, Palette, Rgba};

/// What a helper is given here, and what a loaded machine may add to it.
const DEADLINE: Duration = Duration::from_millis(500);
const SLACK: Duration = Duration::from_millis(1500);
/// However long that takes a loaded machine.
const AGES: Duration = Duration::from_secs(20);

const WHITE: Palette = Palette::for_color(Rgba {
    r: 1.0,
    g: 1.0,
    b: 1.0,
    a: 1.0,
});

fn job(icon: &str) -> Job {
    Job {
        icon: icon.into(),
        symbolic: false,
        palette: WHITE,
        sizes: vec![(20, 2)],
    }
}

/// How many bytes answer it.
const BYTES: usize = 40 * 40 * 4;

/// A program that runs `script`.
fn stand_in(dir: &Path, name: &str, script: &str) -> Helper {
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

/// One test at a time looks at what this process has.
fn alone() -> MutexGuard<'static, ()> {
    static ALONE: Mutex<()> = Mutex::new(());
    ALONE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Mutation check: take what came for the image whatever its length, or do not
/// kill, or do not reap; or take one that is late for one that failed, or the
/// other way round.
#[test]
fn a_helper_that_misbehaves_draws_nothing_and_is_gone() {
    let _alone = alone();
    let dir = tempfile::tempdir().expect("tempdir");
    let before = left_behind();
    let cases = [
        // Whether it is over by itself, and so says something of the image.
        ("hangs", false, "exec sleep 60".to_string()),
        ("spins", true, "while :; do :; done".into()),
        ("eats", true, "exec tail /dev/zero".into()),
        ("crashes", true, "kill -SEGV $$".into()),
        ("exits", true, "exit 0".into()),
        ("never-reads", false, "exec 0<&-; exec sleep 60".into()),
        (
            "too-little",
            true,
            format!("head -c {} /dev/zero", BYTES - 1),
        ),
        ("too-much", true, format!("head -c {} /dev/zero", BYTES + 1)),
        ("without-end", true, "exec cat /dev/zero".into()),
        (
            "in-time-but-stays",
            false,
            format!("head -c {BYTES} /dev/zero; exec sleep 60"),
        ),
    ];
    for (name, ends, script) in cases {
        let helper = stand_in(dir.path(), name, &script);
        let began = Instant::now();
        let drawn = helper.draw(&job("x"), began + DEADLINE);
        let took = began.elapsed();
        assert!(took < DEADLINE + SLACK, "{name} took {took:?}");
        assert_eq!(left_behind(), before, "after {name}");
        if ends {
            let drawn = helper.draw(&job("x"), Instant::now() + AGES);
            assert_eq!(drawn, Err(NoImage::Never), "{name}");
        } else if name == "never-reads" {
            // It may be gone before it is asked, or not.
            assert!(drawn.is_err(), "{name}");
        } else {
            assert_eq!(drawn, Err(NoImage::Late), "{name}");
        }
    }
    let missing = Helper::new("/no/such/program");
    let drawn = missing.draw(&job("x"), Instant::now() + AGES);
    assert_eq!(drawn, Err(NoImage::Late));
}

/// What a helper starts with: nothing of the program's but its limits, set
/// before the request is sent, with a second of processor time for each size.
///
/// Mutation check: drop any of `LIMITS`, `env_clear` or `current_dir`.
#[test]
fn a_helper_has_limits_and_nothing_else() {
    let dir = tempfile::tempdir().expect("tempdir");
    let script = format!(
        r#"request=$(tail -c 9)
limits="$(ulimit -t) $(ulimit -v) $(ulimit -c) $(ulimit -f) $(ulimit -n) $(ulimit -Ht) $(ulimit -Hv)"
[ "$request" = /icon.png ] || exit
[ "$limits" = "2 524288 0 0 16 2 524288" ] || exit
[ "$1 $PWD" = "--decode-icon /" ] || exit
[ "$(compgen -e | grep -vxE 'HOME|XDG_(CONFIG_HOME|DATA_HOME|DATA_DIRS)|LD_LIBRARY_PATH|RAYON_NUM_THREADS|PWD|SHLVL|_|OLDPWD' | wc -l)" = 0 ] || exit
exec head -c {} /dev/zero"#,
        BYTES + 16 * 16 * 4
    );
    let helper = stand_in(dir.path(), "checks", &script);
    let job = Job {
        sizes: vec![(20, 2), (16, 1)],
        ..job("/icon.png")
    };
    let drawn = helper.draw(&job, Instant::now() + AGES).expect("drawn");
    let sizes: Vec<usize> = drawn.iter().map(Vec::len).collect();
    assert_eq!(sizes, [BYTES, 16 * 16 * 4]);
}

/// A dozen files at once, some of them bad: each costs only itself.
///
/// Mutation check: draw them one after the other, or give up at the first bad
/// one, or tell the caller of the wrong one.
#[test]
fn a_bad_file_among_many_costs_only_itself() {
    let _alone = alone();
    let dir = tempfile::tempdir().expect("tempdir");
    let before = left_behind();
    let script = format!(
        "case $(tail -c 5) in *hang) exec sleep 60;; *dies) kill -SEGV $$;; \
         *) exec head -c {BYTES} /dev/zero;; esac"
    );
    let helper = stand_in(dir.path(), "many", &script);
    let icon = |n: usize| match n {
        3 | 4 => "/hang",
        7 => "/dies",
        _ => "/good",
    };
    let jobs: Vec<Job> = (0..40).map(|n| job(icon(n))).collect();
    let drawn = Mutex::new(vec![None; jobs.len()]);
    let began = Instant::now();
    helper.draw_all(&jobs, Duration::from_secs(3), |at, one| {
        drawn.lock().expect("unpoisoned")[at] = Some(one.map(|_| ()));
    });
    let took = began.elapsed();
    assert!(took < Duration::from_secs(6), "two hang at once: {took:?}");
    for (n, one) in drawn.into_inner().expect("unpoisoned").iter().enumerate() {
        let want = match icon(n) {
            "/hang" => Err(NoImage::Late),
            "/dies" => Err(NoImage::Never),
            _ => Ok(()),
        };
        assert_eq!(*one, Some(want), "{n}");
    }
    assert_eq!(left_behind(), before);
}

/// What was drawn ahead is there for every theme of the program, without
/// another helper; a file that failed has none either; one that was late does
/// not stand in the way of the rest, and gets its icon when it is tried again.
///
/// This installs the helper of the whole process: it is the only test here
/// that may.
///
/// Mutation check: keep nothing in `drawn`, or forget what failed, or try what
/// was late at every turn, or do not return it from `prepare`.
#[test]
fn icons_are_drawn_once_and_ahead() {
    let _alone = alone();
    let dir = tempfile::tempdir().expect("tempdir");
    let out = tempfile::tempdir().expect("tempdir");
    let log = out.path().join("log");
    let ready = out.path().join("ready");
    let bytes: usize = [16, 24, 48].iter().map(|side| side * side * 4).sum();
    // It gets the path from the request, which begins with 42 bytes of other
    // things for three sizes.
    install(stand_in(
        out.path(),
        "logs",
        &format!(
            "name=$(tail -c +43); name=${{name##*/}}; exec 3>/dev/null\n\
             mkdir '{log}.'$name.$$ \n\
             case $name in slow.png) [ -e '{ready}' ] || exec sleep 60;; bad.png) exit;; esac\n\
             exec head -c {bytes} /dev/zero",
            log = log.display(),
            ready = ready.display(),
        ),
    ));
    let apps: Vec<String> = ["good", "slow", "bad"].map(String::from).to_vec();
    for app in &apps {
        let file = dir.path().join(format!("{app}.png"));
        std::fs::write(&file, "").expect("written");
        std::fs::write(
            dir.path().join(format!("{app}.desktop")),
            format!(
                "[Desktop Entry]\nName={app}\nExec={app}\nIcon={}\n",
                file.display()
            ),
        )
        .expect("written");
    }
    let started = || {
        let mut names: Vec<String> = std::fs::read_dir(out.path())
            .expect("a dir")
            .flatten()
            .filter_map(|file| {
                let name = file.file_name().into_string().ok()?;
                Some(name.strip_prefix("log.")?.split_once('.')?.0.to_owned())
            })
            .collect();
        names.sort();
        names
    };
    let theme = || IconTheme::with_name_and_roots("none", vec![]);
    let path = |app: &str| dir.path().join(format!("{app}.png"));
    let mut icons = AppIcons::new(vec![dir.path().to_path_buf()], theme());

    let late = icons.prepare(&apps, &[16, 24], Some(DEADLINE));
    assert_eq!(late, ["slow"]);
    assert_eq!(started(), ["bad", "good", "slow"]);
    let generic = AppIcon::Named(GENERIC_APP_ICON.into());
    assert_eq!(icons.icon_for("good"), AppIcon::Path(path("good")));
    assert_eq!(icons.icon_for("bad"), generic);
    assert_eq!(icons.icon_for("slow"), generic, "not waited for again");
    for app in ["good", "bad", "slow"] {
        let mut other = std::thread::scope(|scope| {
            let draw = || {
                theme()
                    .render_path(path(app), 24, 1, false, &WHITE)
                    .is_some()
            };
            scope.spawn(draw).join().expect("no panic")
        });
        assert_eq!(other, app == "good", "{app}");
        other = theme()
            .render_path(path(app), 16, 1, false, &WHITE)
            .is_some();
        assert_eq!(other, app == "good", "{app}");
    }
    assert!(icons.prepare(&apps, &[16, 24], Some(DEADLINE)).is_empty());
    assert_eq!(started(), ["bad", "good", "slow"], "once each");

    std::fs::write(&ready, "").expect("written");
    let slow = ["slow".to_owned()];
    assert!(icons.prepare(&slow, &[16, 24], None).is_empty());
    assert!(
        theme()
            .render_path(path("slow"), 24, 1, false, &WHITE)
            .is_some()
    );
    assert!(icons.refresh(), "there is an icon to be had");
    assert_eq!(icons.icon_for("slow"), AppIcon::Path(path("slow")));
    assert!(!icons.refresh());
}
