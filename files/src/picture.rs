//! The picture of a file, for the details panel.
//!
//! A file may be from anywhere, so none is decoded here: that is done by a process of its own with
//! limits on time and memory, which opens it too, and only if it is a regular file
//! (`icons/src/helper.rs`).

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Sender, channel};
use std::time::{Duration, Instant};

use icedtea_contract::Pixels;
use icedtea_ui::css::value::Rgba;
use icedtea_ui::icons::helper::{Helper, Job, Piece};
use icedtea_ui::icons::{Palette, Picture};
use icedtea_ui::widgets::picture::DecodedPicture;

/// How long one may take, and how much of that on a processor, in seconds. A photo of 24 megapixels
/// takes a tenth of it.
const PATIENCE: Duration = Duration::from_secs(10);
const SECONDS: u64 = 5;

/// How many pixels its longer side has: enough for the panel on a screen of twice the usual
/// density.
const SIDE: u32 = 2 * crate::view::PICTURE.0 as u32;

/// Symbols have no colour of their own. This one can be seen on a dark panel and on a light one.
const SYMBOLIC: Rgba = Rgba {
    r: 0.5,
    g: 0.5,
    b: 0.5,
    a: 1.0,
};

/// Draw what is asked for, one at a time, on a thread. If more is asked for meanwhile, only the
/// last of it is drawn. It ends with the sender.
pub fn spawn(
    helper: Helper,
    done: impl Fn(PathBuf, Option<DecodedPicture>) + Send + 'static,
) -> std::io::Result<Sender<PathBuf>> {
    let (ask, asked) = channel::<PathBuf>();
    let helper = helper.with_seconds(SECONDS);
    let work = move || {
        while let Some(path) = crate::work::last(&asked) {
            let picture = draw(&helper, &path);
            done(path, picture);
        }
    };
    let thread = std::thread::Builder::new().name("files-picture".into());
    thread.spawn(work)?;
    Ok(ask)
}

fn draw(helper: &Helper, path: &Path) -> Option<DecodedPicture> {
    let job = Job {
        icon: path.as_os_str().to_owned(),
        symbolic: false,
        sizes: vec![(SIDE, 1)],
        known: Vec::new(),
    };
    let drawing = helper.draw(&job, Instant::now() + PATIENCE);
    match drawing.pieces.into_iter().next()? {
        Piece::Picture { picture, .. } => whole(&picture),
        Piece::Same | Piece::Nothing { .. } => None,
    }
}

/// `picture` without what a square has above and below a wide one, or beside a high one.
fn whole(picture: &Picture) -> Option<DecodedPicture> {
    let side = usize::try_from(picture.side()).ok()?;
    let pixels = picture.coloured(&Palette::for_color(SYMBOLIC));
    let is_seen = |x: usize, y: usize| pixels[(y * side + x) * 4 + 3] != 0;
    let above = (0..side / 2).find(|&y| {
        let mut row = 0..side;
        row.any(|x| is_seen(x, y) || is_seen(x, side - 1 - y))
    })?;
    let beside = (0..side / 2).find(|&x| {
        let mut column = 0..side;
        column.any(|y| is_seen(x, y) || is_seen(side - 1 - x, y))
    })?;
    let rows = pixels.chunks_exact(side * 4).skip(above);
    let rows = rows.take(side - 2 * above);
    let cut: Vec<u8> = rows
        .flat_map(|row| &row[beside * 4..(side - beside) * 4])
        .copied()
        .collect();
    // They come multiplied by how opaque they are.
    let cut: Vec<u8> = cut
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|&[r, g, b, a]| {
            let own = |part: u8| (u32::from(part) * 255 / u32::from(a).max(1)).min(255) as u8;
            [own(r), own(g), own(b), a]
        })
        .collect();
    let of = |cut: usize| u32::try_from(side - 2 * cut).ok();
    let pixels = Pixels::new(of(beside)?, of(above)?, cut)?;
    DecodedPicture::from_pixels(pixels, SIDE)
}
