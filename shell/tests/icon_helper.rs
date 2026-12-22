//! The shell's binary as the process that decodes icons, over files made to
//! harm it: whatever happens, it is over by its deadline, and no process or
//! descriptor stays behind.

#[path = "../../icons/tests/support/hostile.rs"]
mod hostile;
mod support;

use std::os::fd::AsRawFd as _;
use std::time::{Duration, Instant};

use hostile::{RED, svg};
use icedtea_ui::css::value::Rgba;
use icedtea_ui::icons::Palette;
use icedtea_ui::icons::helper::{End, Helper, Job, Piece};
use support::TempDir;

const DEADLINE: Duration = Duration::from_millis(500);
const SLACK: Duration = Duration::from_millis(1500);

fn shell() -> Helper {
    Helper::new(env!("CARGO_BIN_EXE_icedtea-shell"))
}

fn job(icon: &str) -> Job {
    Job {
        icon: icon.into(),
        symbolic: false,
        sizes: vec![(20, 2), (16, 1)],
        known: vec![],
    }
}

/// The colour of every pixel `job` is drawn with, if it is one, however long
/// that takes a loaded machine. A symbolic icon is shown in green.
fn colour(job: &Job) -> Option<[u8; 4]> {
    let drawing = shell().draw(job, Instant::now() + Duration::from_secs(20));
    assert_eq!(drawing.end, End::Finished, "{}", job.icon.display());
    let green = Palette::for_color(Rgba {
        r: 0.0,
        g: 1.0,
        b: 0.0,
        a: 1.0,
    });
    let mut drawn = Vec::new();
    for piece in drawing.pieces {
        match piece {
            Piece::Picture { picture, .. } => drawn.extend_from_slice(&picture.coloured(&green)),
            Piece::Nothing { .. } => return None,
            Piece::Same => panic!("nothing was known"),
        }
    }
    assert_eq!(drawn.len(), (40 * 40 + 16 * 16) * 4);
    let pixels = drawn.as_chunks::<4>().0;
    pixels
        .iter()
        .all(|px| *px == pixels[0])
        .then_some(pixels[0])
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

/// Mutation check: leave out the deadline in `read_exactly`, and the limits.
#[test]
fn a_hostile_file_costs_one_deadline_and_leaves_nothing() {
    let dir = TempDir::new("helper-hostile");
    let files = hostile::files(dir.path());
    let before = left_behind();
    for file in files {
        let began = Instant::now();
        let drawn = shell().draw(&job(&file.to_string_lossy()), began + DEADLINE);
        let took = began.elapsed();
        eprintln!(
            "{took:>8.1?} {:<5} {}",
            drawn.end == End::Finished,
            file.display()
        );
        assert!(took < DEADLINE + SLACK, "{} took {took:?}", file.display());
        assert_eq!(left_behind(), before, "after {}", file.display());
    }
    // And none of it carries over to the next image.
    let good = dir.path().join("good.svg");
    std::fs::write(&good, svg(RED)).expect("written");
    assert_eq!(
        colour(&job(&good.to_string_lossy())),
        Some([255, 0, 0, 255])
    );
}

/// It has its own limit on descriptors by the time it waits for its request.
///
/// Mutation check: leave the limit out.
#[test]
fn a_helper_may_not_have_many_descriptors() {
    use std::process::{Command, Stdio};

    let mut helper = Command::new(env!("CARGO_BIN_EXE_icedtea-shell"))
        .arg(icedtea_ui::icons::helper::HELPER_ARG)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("started");
    let limits = format!("/proc/{}/limits", helper.id());
    let limited = || {
        let limits = std::fs::read_to_string(&limits).expect("it waits");
        let files = limits
            .lines()
            .find(|line| line.starts_with("Max open files"));
        files.is_some_and(|line| line.split_whitespace().skip(3).take(2).eq(["16", "16"]))
    };
    let end = Instant::now() + Duration::from_secs(20);
    while !limited() {
        assert!(Instant::now() < end, "it has no limit");
        std::thread::sleep(Duration::from_millis(5));
    }
    drop(helper.stdin.take());
    helper.wait().expect("over");
}

/// However many descriptors a library left open for its children: more than a
/// helper is allowed to have.
///
/// Mutation check: set the limit before they are closed.
#[test]
fn what_a_helper_inherits_does_not_keep_it_from_drawing() {
    let dir = TempDir::new("helper-inherits");
    let good = dir.path().join("good.svg");
    std::fs::write(&good, svg(RED)).expect("written");
    let program = dir.path().join("leaves-them-open");
    let shell = env!("CARGO_BIN_EXE_icedtea-shell");
    let script = format!(
        r#"#!/bin/bash
for fd in {{3..60}}; do eval "exec $fd</dev/null"; done
exec {shell} "$@""#
    );
    std::fs::write(&program, script).expect("written");
    let may_run = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&program, may_run).expect("executable");
    let job = job(&good.to_string_lossy());
    let drawing = Helper::new(program).draw(&job, Instant::now() + Duration::from_secs(20));
    let pictures = |piece: &Piece| matches!(piece, Piece::Picture { .. });
    assert_eq!(drawing.end, End::Finished);
    assert_eq!(drawing.pieces.iter().filter(|p| pictures(p)).count(), 2);
}

/// A document is one whatever it is called, a symbolic one has the colours it
/// was asked for in, and a name is looked up in the user's theme.
///
/// Mutation check: go by the extension alone, or leave
/// `symbolic` out of the request.
#[test]
fn a_helper_draws_what_it_is_asked_for() {
    let dir = TempDir::new("helper-good");
    let write = |name: &str| {
        let path = dir.path().join(name);
        std::fs::write(&path, svg(RED)).expect("written");
        job(&path.to_string_lossy())
    };
    let (red, green) = (Some([255, 0, 0, 255]), Some([0, 255, 0, 255]));
    for name in ["app.svg", "an app.SVG", "app", "app.png"] {
        assert_eq!(colour(&write(name)), red, "{name}");
    }
    assert_eq!(colour(&write("app-symbolic.svg")), green);
    let symbolic = Job {
        symbolic: true,
        ..write("app.svg")
    };
    assert_eq!(colour(&symbolic), green);
    for name in ["/no/such.png", "icedtea-no-such-icon", "../escape", ""] {
        assert_eq!(colour(&job(name)), None, "{name}");
    }
}

/// A descriptor that some library left open for this program's children is not
/// one the helper has.
///
/// Mutation check: leave out `close_inherited`.
#[test]
fn a_helper_has_no_descriptor_of_the_shells() {
    let dir = TempDir::new("helper-fds");
    let path = dir.path().join("secret.svg");
    std::fs::write(&path, svg(RED)).expect("written");
    let file = std::fs::File::open(&path).expect("opened");
    rustix::io::fcntl_setfd(&file, rustix::io::FdFlags::empty()).expect("inherited");
    let there = format!("/proc/self/fd/{}", file.as_raw_fd());
    assert_eq!(colour(&job(&there)), None);
    assert_eq!(
        colour(&job(&path.to_string_lossy())),
        Some([255, 0, 0, 255])
    );
}

/// What is known already is not drawn again, until the file is another.
///
/// Mutation check: leave the versions out of the request, or the time of the
/// file out of the version.
#[test]
fn a_helper_says_when_nothing_changed() {
    let dir = TempDir::new("helper-same");
    let path = dir.path().join("app.svg");
    std::fs::write(&path, svg(RED)).expect("written");
    let ask = |known: Vec<u64>| {
        let job = Job {
            known,
            ..job(&path.to_string_lossy())
        };
        let drawing = shell().draw(&job, Instant::now() + Duration::from_secs(20));
        assert_eq!(drawing.end, End::Finished);
        drawing.pieces
    };
    let first = ask(vec![]);
    let Piece::Picture { version, .. } = first[0] else {
        panic!("{first:?}");
    };
    assert_ne!(version, 0);
    assert_eq!(ask(vec![version; 2]), [Piece::Same, Piece::Same]);
    let partly = ask(vec![0, version]);
    assert_eq!(partly, [first[0].clone(), Piece::Same]);
    let later = std::time::SystemTime::now() + Duration::from_secs(5);
    let file = std::fs::File::options().write(true).open(&path);
    file.and_then(|file| file.set_modified(later))
        .expect("touched");
    assert_ne!(ask(vec![version; 2])[0], Piece::Same);
    std::fs::remove_file(&path).expect("removed");
    assert_eq!(
        ask(vec![version; 2]),
        [Piece::Nothing { version: 0 }, Piece::Nothing { version: 0 }]
    );
}

/// From the start of a helper to its pixels. Not a limit, a number to look at:
/// `--run-ignored only --no-capture`.
#[test]
#[ignore = "a measurement"]
fn what_one_icon_costs() {
    let dir = TempDir::new("helper-cost");
    let file = dir.path().join("icon.svg");
    std::fs::write(&file, svg(RED)).expect("written");
    for name in [&*file.to_string_lossy(), "dialog-information"] {
        let mut took: Vec<Duration> = (0..50)
            .map(|_| {
                let began = Instant::now();
                let _ = colour(&job(name));
                began.elapsed()
            })
            .collect();
        took.sort_unstable();
        eprintln!("{name}: median {:?}, worst {:?}", took[25], took[49]);
    }
}
