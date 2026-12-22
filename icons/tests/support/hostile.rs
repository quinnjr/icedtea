//! Icon files made to harm whoever decodes them.

use std::path::{Path, PathBuf};

/// An SVG document of 16 a side.
pub fn svg(body: &str) -> Vec<u8> {
    format!(r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16">{body}</svg>"#).into()
}

pub const RED: &str = r##"<rect width="16" height="16" fill="#ff0000"/>"##;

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

/// Every file that got past some guard in some review, back when the programs
/// that show icons decoded them themselves.
pub fn files(dir: &Path) -> Vec<PathBuf> {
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
        // As deep, but not to who counts tags.
        ("quoted.svg", svg(&r#"<g a="/>">"#.repeat(60_000))),
        ("commented.svg", svg(&"<g><!--</g-->".repeat(60_000))),
        ("tera.png", png_header(1_000_000, 1_000_000)),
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
    let twice = r##"<g id="a"><use href="#a"/><use href="#a"/></g>"##;
    files.push(("twice.svg", svg(twice)));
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
