//! Pictures through the program's own helper process.

use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;
use std::time::Duration;

use icedtea_files::picture::spawn;
use icedtea_ui::icons::helper::Helper;

/// One as large as a 4K screen is drawn in its own shape, and small. What is none, or a pipe, or
/// not there, has an answer as well, and holds up none that comes after it.
// Mutation checks: leave the square around it; draw icons' second of time;
// have symbols without a colour.
#[test]
fn a_picture_is_drawn_and_nothing_else() {
    let dir = tempfile::tempdir().expect("a directory");
    let at = |name: &str| dir.path().join(name);
    let wallpapers = concat!(env!("CARGO_MANIFEST_DIR"), "/../session/assets/wallpapers");
    let large = Path::new(wallpapers).join("waves-light.png");
    std::fs::write(at("text.png"), "no picture").expect("written");
    let fifo = rustix::fs::FileType::Fifo;
    let all = rustix::fs::Mode::RWXU;
    rustix::fs::mknodat(rustix::fs::CWD, at("pipe.png"), fifo, all, 0).expect("made");

    // A symbol for a theme of icons has the colour that it is given.
    let symbol = r#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"><path d="M0 0h16v16H0z"/></svg>"#;
    std::fs::write(at("go-symbolic.svg"), symbol).expect("written");

    let (tx, drawn) = channel();
    let done = move |path: PathBuf, picture| {
        let _ = tx.send((path, picture));
    };
    let helper = Helper::new(env!("CARGO_BIN_EXE_icedtea-files"));
    let ask = spawn(helper, done).expect("a thread");
    for path in [
        at("pipe.png"),
        at("text.png"),
        at("none.png"),
        at("go-symbolic.svg"),
        large,
    ] {
        ask.send(path.clone()).expect("it is there");
        let answer = drawn.recv_timeout(Duration::from_secs(60));
        let (of, picture) = answer.expect("an answer");
        assert_eq!(of, path);
        let size = picture.map(|picture| (picture.width(), picture.height()));
        let expected = match path.extension().and_then(|ending| ending.to_str()) {
            Some("svg") => Some((388, 388)),
            _ => path.starts_with(wallpapers).then_some((388, 218)),
        };
        assert_eq!(size, expected, "{}", path.display());
    }
}
