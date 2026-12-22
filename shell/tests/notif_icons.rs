//! The processes that decode notification icons: the shell's own binary, over
//! files made to harm it, and stand-ins that do what no file here can make it
//! do. Whatever happens, it is over by its deadline, and no process or
//! descriptor stays behind.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use icedtea_contract::{Icon, Pixels};
use icedtea_shell::notif_client::test_key;
use icedtea_shell::notif_icons::{Helper, IconJob, IconLoader, LoadedIcon, NoImage};

mod support;
use support::TempDir;

/// What a helper is given here, and what a loaded machine may add to it.
const DEADLINE: Duration = Duration::from_millis(500);
const SLACK: Duration = Duration::from_millis(1500);

/// 20 px at scale 2.
const SIDE: u32 = 40;

fn shell() -> Helper {
    Helper::new(env!("CARGO_BIN_EXE_icedtea-shell"))
}

/// Draw `name`, however long that takes a loaded machine.
fn draw(helper: &Helper, name: &str) -> Option<Pixels> {
    draw_in_time(helper, name).ok()
}

fn draw_in_time(helper: &Helper, name: &str) -> Result<Pixels, NoImage> {
    helper.draw(name, 2, Instant::now() + Duration::from_secs(20))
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

/// One test at a time looks at what this process has.
fn alone() -> MutexGuard<'static, ()> {
    static ALONE: Mutex<()> = Mutex::new(());
    ALONE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn svg(body: &str) -> Vec<u8> {
    format!(r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16">{body}</svg>"#).into()
}

const RED: &str = r##"<rect width="16" height="16" fill="#ff0000"/>"##;

fn is_red(pixels: Option<Pixels>) -> bool {
    pixels.is_some_and(|p| {
        (p.width(), p.height()) == (SIDE, SIDE)
            && p.rgba()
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
    let file = write("an app.SVG", &svg(RED));
    assert!(is_red(draw(&shell(), &file)));
    let uri = format!("file://{}", file.replace(' ', "%20"));
    assert!(is_red(draw(&shell(), &uri)));
    // The document's own size, not the box's.
    let sized = r##"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><rect width="8" height="8" fill="#ff0000"/></svg>"##;
    assert!(is_red(draw(
        &shell(),
        &write("sized.svg", sized.as_bytes())
    )));
    // Mutation check: take one with nothing to see in it.
    let empty = write("empty.svg", &svg("<g/>"));
    for name in [
        &empty,
        "/no/such.png",
        "icedtea-no-such-icon",
        "../escape",
        "",
    ] {
        assert!(draw(&shell(), name).is_none(), "{name}");
    }
}

/// A PNG that declares `side` pixels a side and holds hardly any.
fn png_header(width: u32, height: u32) -> Vec<u8> {
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    png.extend(width.to_be_bytes());
    png.extend(height.to_be_bytes());
    png.extend([8, 6, 0, 0, 0, 0, 0, 0, 0]);
    png
}

fn base64(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let three = |c: &[u8]| {
        let at = |i: usize| u32::from(c.get(i).copied().unwrap_or(0));
        let bits = at(0) << 16 | at(1) << 8 | at(2);
        [18, 12, 6, 0].map(|shift| DIGITS[(bits >> shift & 63) as usize] as char)
    };
    bytes.chunks(3).flat_map(three).collect()
}

/// An animated WebP: a canvas of 16x16, and a frame whose bitstream is `side`
/// a side.
fn webp(side: u16) -> Vec<u8> {
    let chunk = |name: &[u8; 4], payload: &[u8]| {
        let mut out = name.to_vec();
        out.extend((payload.len() as u32).to_le_bytes());
        out.extend(payload);
        out.resize(out.len().next_multiple_of(2), 0);
        out
    };
    let [low, high] = side.to_le_bytes();
    let mut vp8 = vec![0x10, 0, 0, 0x9d, 0x01, 0x2a, low, high, low, high];
    vp8.extend([0; 16]);
    let mut frame = vec![0, 0, 0, 0, 0, 0, 15, 0, 0, 15, 0, 0, 0, 0, 0, 0];
    frame.extend(chunk(b"ALPH", &[0; 257]));
    frame.extend(chunk(b"VP8 ", &vp8));
    let mut body = b"WEBP".to_vec();
    body.extend(chunk(b"VP8X", &[2, 0, 0, 0, 15, 0, 0, 15, 0, 0]));
    body.extend(chunk(b"ANIM", &[0; 6]));
    body.extend(chunk(b"ANMF", &frame));
    let mut file = b"RIFF".to_vec();
    file.extend((body.len() as u32).to_le_bytes());
    file.extend(body);
    file
}

/// Every file that got past the shell's guards in some review, back when it
/// decoded them itself.
fn hostile(dir: &Path) -> Vec<PathBuf> {
    let mib = 1024 * 1024;
    let mut files: Vec<(&str, Vec<u8>)> = vec![
        ("huge.png", png_header(60_000, 60_000)),
        ("huge.gif", b"GIF89a\xff\xff\xff\xff\0\0\0".to_vec()),
        (
            "huge.jpg",
            b"\xff\xd8\xff\xc0\0\x0b\x08\xff\xff\xff\xff\x01\x01\x11\0".to_vec(),
        ),
        ("frame.webp", webp(16_383)),
        ("panics.webp", webp(32)),
        ("less.svg", vec![b'<'; mib]),
        ("tags.svg", "<a".repeat(mib / 2).into()),
        ("deep.svg", svg(&"<g>".repeat(300_000))),
    ];
    let mut bmp = b"BM".to_vec();
    bmp.resize(54, 0);
    bmp[14] = 40;
    bmp[18..22].copy_from_slice(&60_000i32.to_le_bytes());
    bmp[22..26].copy_from_slice(&60_000i32.to_le_bytes());
    files.push(("huge.bmp", bmp));
    let inner = png_header(4_000_000, 2_000_000_000);
    let mut ico = vec![0, 0, 1, 0, 1, 0, 1, 1, 0, 0, 1, 0, 32, 0];
    ico.extend((inner.len() as u32).to_le_bytes());
    ico.extend(22u32.to_le_bytes());
    ico.extend(&inner);
    files.push(("inner.ico", ico));
    let embedded = format!(
        r#"<image width="16" height="16" href="data:image/png;base64,{}"/>"#,
        base64(&inner)
    );
    files.push(("embedded.svg", svg(&embedded)));
    let shapes = |shape: &str, n: usize| svg(&shape.repeat(n));
    let line = r#"<path d="M0 0H1000000" stroke="red" stroke-dasharray="0.0001"/>"#;
    files.extend([
        ("circle.svg", shapes(r#"<circle r="1000000"/>"#, 1000)),
        (
            "ellipse.svg",
            shapes(
                r#"<ellipse rx="1e7" ry="3e6" stroke="red" stroke-width="1e6"/>"#,
                1000,
            ),
        ),
        ("dashes.svg", shapes(line, 1)),
        (
            "far.svg",
            shapes(r#"<path d="M-1e30 0L1e30 1e30 8 -1e30z"/>"#, 1000),
        ),
    ]);
    // Ten to the ninth copies, and one of itself.
    let mut nested = r#"<g id="u0"><rect width="16" height="16"/></g>"#.to_string();
    for level in 1..10 {
        let uses = format!(r##"<use href="#u{}"/>"##, level - 1).repeat(10);
        nested += &format!(r#"<g id="u{level}">{uses}</g>"#);
    }
    files.push(("uses.svg", svg(&nested)));
    let itself = r##"<g id="a"><use href="#a"/><use href="#a"/><use href="#a"/></g>"##;
    files.push(("itself.svg", svg(itself)));
    let clips: String = (0..3000)
        .map(|i| {
            format!(
                r##"<clipPath id="c{i}"><path d="M0 0h1600v1600z"/></clipPath><g clip-path="url(#c{i})"><path d="M0 0h1600v1600z"/></g>"##
            )
        })
        .collect();
    files.push(("clips.svg", svg(&clips)));
    let symbols = r##"<use href="#s"/>"##.repeat(900);
    let shapes = r#"<path fill="none" d="M0 0h16v16z"/>"#.repeat(900);
    files.push((
        "many-symbolic.svg",
        svg(&format!(r#"<g id="s">{shapes}</g>{symbols}"#)),
    ));
    let declarations = "fill:red;".repeat(100_000);
    files.push((
        "style.svg",
        svg(&format!(r#"<rect style="{declarations}"/>"#)),
    ));
    let rules: String = (0..50_000)
        .map(|i| format!("g g .c{i}{{fill:red}}"))
        .collect();
    let styled = format!("<style>{rules}</style>{}", "<g class='c1'/>".repeat(900));
    files.push(("rules.svg", svg(&styled)));
    let mut large = svg(RED);
    large.resize(9 * mib, b' ');
    files.push(("large.svg", large));
    let written = files.into_iter().map(|(name, bytes)| {
        let path = dir.join(name);
        std::fs::write(&path, bytes).expect("written");
        path
    });
    let mut paths: Vec<PathBuf> = written.collect();
    let fifo = dir.join("fifo.png");
    let made = std::process::Command::new("mkfifo").arg(&fifo).status();
    assert!(made.expect("mkfifo runs").success());
    paths.extend([fifo, "/dev/zero".into(), "/dev/tty".into(), dir.to_owned()]);
    paths
}

/// Mutation check: leave out the deadline in `read_exactly`, and the limits.
#[test]
fn a_hostile_file_costs_one_deadline_and_leaves_nothing() {
    let _alone = alone();
    let dir = TempDir::new("icons-hostile");
    let files = hostile(dir.path());
    let before = left_behind();
    for file in files {
        let began = Instant::now();
        let drawn = shell().draw(&file.to_string_lossy(), 2, began + DEADLINE);
        let took = began.elapsed();
        eprintln!("{:>8.1?} {:<5} {}", took, drawn.is_ok(), file.display());
        assert!(took < DEADLINE + SLACK, "{} took {took:?}", file.display());
        assert_eq!(left_behind(), before, "after {}", file.display());
    }
    // And none of it carries over to the next image.
    let good = dir.path().join("good.svg");
    std::fs::write(&good, svg(RED)).expect("written");
    assert!(is_red(draw(&shell(), &good.to_string_lossy())));
}

/// Mutation check: take what came for the image whatever its length, or do not
/// kill, or do not reap; or take one that is late for one that failed, or the
/// other way round.
#[test]
fn a_helper_that_misbehaves_draws_nothing_and_is_gone() {
    let _alone = alone();
    let dir = TempDir::new("icons-stand-ins");
    let bytes = SIDE * SIDE * 4;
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
            format!("head -c {} /dev/zero", bytes - 1),
        ),
        ("too-much", true, format!("head -c {} /dev/zero", bytes + 1)),
        ("without-end", true, "exec cat /dev/zero".into()),
        (
            "in-time-but-stays",
            false,
            format!("head -c {bytes} /dev/zero; exec sleep 60"),
        ),
    ];
    for (name, ends, script) in cases {
        let helper = stand_in(dir.path(), name, &script);
        let began = Instant::now();
        let drawn = helper.draw("x", 2, began + DEADLINE);
        let took = began.elapsed();
        assert!(took < DEADLINE + SLACK, "{name} took {took:?}");
        assert_eq!(left_behind(), before, "after {name}");
        if ends {
            assert_eq!(draw_in_time(&helper, "x"), Err(NoImage::Never), "{name}");
        } else if name == "never-reads" {
            // It may be gone before it is asked, or not.
            assert!(drawn.is_err(), "{name}");
        } else {
            assert_eq!(drawn, Err(NoImage::Late), "{name}");
        }
    }
    let missing = Helper::new("/no/such/program");
    assert_eq!(draw_in_time(&missing, "x"), Err(NoImage::Late));
    let whole = stand_in(
        dir.path(),
        "good",
        &format!("exec head -c {bytes} /dev/zero"),
    );
    assert!(draw(&whole, "x").is_some());
}

/// What a helper starts with: nothing of the shell's but its limits.
///
/// Mutation check: drop any of `LIMITS`, `env_clear` or `current_dir`.
#[test]
fn a_helper_has_limits_and_nothing_else() {
    let dir = TempDir::new("icons-limits");
    // The limits are set before the request is sent. (`ls` has one more
    // descriptor, for the directory it lists.)
    let script = format!(
        r#"request=$(tr '\2' 2)
limits="$(ulimit -t) $(ulimit -v) $(ulimit -c) $(ulimit -f) $(ulimit -n) $(ulimit -Ht) $(ulimit -Hv)"
[ "$request" = 2/icon.png ] || exit
[ "$limits" = "1 524288 0 0 16 1 524288" ] || exit
[ "$1 $PWD" = "--decode-icon /" ] || exit
[ "$(compgen -e | grep -vxE 'HOME|XDG_(CONFIG_HOME|DATA_HOME|DATA_DIRS)|LD_LIBRARY_PATH|RAYON_NUM_THREADS|PWD|SHLVL|_|OLDPWD' | wc -l)" = 0 ] || exit
exec head -c {} /dev/zero"#,
        SIDE * SIDE * 4
    );
    let helper = stand_in(dir.path(), "checks", &script);
    assert!(draw(&helper, "/icon.png").is_some());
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
        scale: 2,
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
    let _alone = alone();
    let dir = TempDir::new("icons-fair");
    let before = left_behind();
    let script = format!(
        "case $(tr -d '\\2') in *hang*) exec sleep 60;; *good*) exec head -c {} /dev/zero;; esac",
        SIDE * SIDE * 4
    );
    let (loader, done) = loader(stand_in(dir.path(), "fair", &script));
    let hog = |id| job("hog", id, &["/hang/1", "/hang/2", "/hang/3"]);
    let began = Instant::now();
    loader.want(vec![
        hog(1),
        job("hog", 2, &["/hang/1"]),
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
    // name, and time left when that is late.)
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

/// From the start of a helper to its pixels. Not a limit, a number to look at:
/// `--run-ignored only --no-capture`.
#[test]
#[ignore = "a measurement"]
fn what_one_icon_costs() {
    let dir = TempDir::new("icons-cost");
    let file = dir.path().join("icon.svg");
    std::fs::write(&file, svg(RED)).expect("written");
    for name in [&*file.to_string_lossy(), "dialog-information"] {
        let mut took: Vec<Duration> = (0..50)
            .map(|_| {
                let began = Instant::now();
                let _ = draw(&shell(), name);
                began.elapsed()
            })
            .collect();
        took.sort_unstable();
        eprintln!("{name}: median {:?}, worst {:?}", took[25], took[49]);
    }
}
