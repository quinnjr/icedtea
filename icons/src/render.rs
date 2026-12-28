//! Rasterising one located icon file at a requested pixel size.
//!
//! SVG goes through `render_svg_in_container`, which maps the document's
//! `viewBox` into the target box via `preserveAspectRatio` without
//! distorting it — GTK's icon-scaling contract exactly. PNG goes through
//! [`decode`] and `resample`.
//!
//! Every failure is `None`, logged once per path: an icon file is untrusted
//! input, and a theme with one corrupt PNG in it must draw `image-missing`
//! there and everything else normally.

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use skia_rs_safe::canvas::Surface;
use skia_rs_safe::codec::Image;
use skia_rs_safe::core::Color;
use skia_rs_safe::svg::{SvgDom, render_svg_in_container};

use super::decode::{Bounds, decode};
use super::picture::Picture;
use super::theme::Palette;
use super::{IconFormat, MAX_ICON_PX, Rgba, symbolic};

thread_local! {
    /// Paths already complained about, so a broken icon in a hot paint path
    /// logs once rather than every frame.
    static LOGGED: RefCell<HashSet<PathBuf>> = RefCell::new(HashSet::new());
}

/// The most distinct paths remembered as already-logged.
const MAX_LOGGED: usize = 4096;

/// Log `message` for `path`, once per path per thread.
pub(crate) fn log_once(path: &Path, message: &'static str) {
    LOGGED.with(|logged| {
        let mut logged = logged.borrow_mut();
        if logged.len() >= MAX_LOGGED {
            logged.clear();
        }
        if logged.insert(path.to_path_buf()) {
            tracing::debug!(path = %path.display(), "{message}");
        }
    });
}

/// The largest icon file that is read, in bytes: more than a photo of 24
/// megapixels takes, at the best quality a camera has.
const MAX_FILE: u64 = 32 * 1024 * 1024;

/// Read one icon file, logging a failure once per path. Only a regular file:
/// to open a pipe is to wait for its other end, and opening a device can act
/// (power a camera, toggle a serial line). And only up to [`MAX_FILE`].
pub(crate) fn read_icon_bytes(path: &Path) -> Option<Vec<u8>> {
    let bytes = read_bounded(path);
    if bytes.is_none() {
        log_once(path, "icon file could not be read");
    }
    bytes
}

fn read_bounded(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    if !std::fs::metadata(path).is_ok_and(|meta| meta.is_file()) {
        return None;
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    // Another may have taken its place in between.
    if !file.metadata().is_ok_and(|meta| meta.is_file()) {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= MAX_FILE).then_some(bytes)
}

/// The device pixel size an icon is rasterised at: `size * scale`, clamped
/// into `1..=MAX_ICON_PX`.
///
/// Both inputs come from CSS, where `-gtk-icon-size: 0` and
/// `-gtk-icon-size: 1e9px` are legal declarations.
#[must_use]
pub fn pixel_size(size: u32, scale: u32) -> i32 {
    let px = u64::from(size.max(1)) * u64::from(scale.max(1));
    px.clamp(1, u64::from(MAX_ICON_PX)) as i32
}

/// An icon file that was read, to be drawn at any size.
pub(crate) enum Source {
    Document(Box<SvgDom>),
    /// And the way up that it is to be shown ([`exif_orientation`]).
    Image(Image, u16),
}

/// Rasterise an already-parsed document.
fn render_dom(dom: &SvgDom, px: i32) -> Option<Vec<u8>> {
    let mut surface = Surface::new_raster_n32_premul(px, px)?;
    {
        let mut canvas = surface.canvas();
        canvas.clear(Color::TRANSPARENT);
        render_svg_in_container(dom, &mut canvas, px as f32, px as f32);
    }
    Some(surface.pixels().to_vec())
}

/// Whether `bytes`, of a file whose name does not say, are an SVG document:
/// XML with an `<svg>` in it. (No format of [`crate::decode`]'s starts with a `<`.)
fn is_svg(bytes: &[u8]) -> bool {
    let text = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    text.trim_ascii_start().starts_with(b"<") && text.windows(4).any(|tag| tag == b"<svg")
}

/// The icon file at `path`: an SVG document if `format` or its beginning says
/// so, else whatever the codecs make of it.
pub(crate) fn read(path: &Path, format: IconFormat) -> Option<Source> {
    if format == IconFormat::Xpm {
        log_once(path, "XPM icons are located but not decoded");
        return None;
    }
    let bytes = read_icon_bytes(path)?;
    if format == IconFormat::Svg || is_svg(&bytes) {
        // `parse_svg` takes `&str`; an icon file need not be valid UTF-8, and
        // a lossy read keeps every ASCII tag and attribute intact.
        let dom = super::svg_parse_logged(path, &String::from_utf8_lossy(&bytes))?;
        return Some(Source::Document(Box::new(dom)));
    }
    let Some(image) = decode(&bytes, Bounds::CHOSEN) else {
        log_once(path, "icon image could not be decoded, or is too large");
        return None;
    };
    let orientation = exif_orientation(&bytes).unwrap_or(1);
    Some(Source::Image(image, orientation))
}

/// `source` as a square of `side` pixels: a document through
/// `render_svg_in_container` (which honours `preserveAspectRatio`, i.e. GTK's
/// icon-scaling contract), an image through [`resample`], and a photo the way up
/// that its camera noted. Only a document has
/// colours to replace if it is `symbolic`.
pub(crate) fn draw(source: &Source, side: i32, symbolic: bool) -> Option<Picture> {
    match source {
        Source::Document(dom) if symbolic => {
            let colour = |r: u8, g: u8, b: u8| {
                let [r, g, b] = [r, g, b].map(f32::from);
                Rgba { r, g, b, a: 1.0 }
            };
            let (black, red) = (colour(0, 0, 0), colour(1, 0, 0));
            let none = Palette {
                foreground: black,
                success: black,
                warning: black,
                error: black,
            };
            let three = Palette {
                foreground: red,
                success: colour(0, 1, 0),
                warning: colour(0, 0, 1),
                error: black,
            };
            let last = Palette { error: red, ..none };
            let draw = |palette| render_dom(&symbolic::recolour(dom, palette), side);
            Picture::from_drawings(side, &draw(&none)?, &draw(&three)?, &draw(&last)?)
        }
        Source::Document(dom) => Picture::new(side, false, render_dom(dom, side)?),
        Source::Image(image, orientation) => {
            let own_size = (image.width(), image.height()) == (side, side);
            let pixels = if own_size {
                premultiplied_rgba(image)?
            } else {
                resample(image, side)?
            };
            Picture::new(side, false, upright(pixels, side, *orientation)?)
        }
    }
}

/// Scale `image` to fit `px × px`, centred, with nothing drawn where it is
/// not square.
///
/// `Canvas::draw_image_rect` takes the nearest pixel, which leaves out every
/// third row and column of a 48 px icon drawn at 32 px and with them the thin
/// strokes icons are made of. Here every pixel of the source counts: each one
/// of the result is an average around its place in the source, weighted by a
/// tent as wide as two pixels of whichever of the two is coarser.
fn resample(image: &Image, px: i32) -> Option<Vec<u8>> {
    let source = premultiplied_rgba(image)?;
    let (width, height) = (
        usize::try_from(image.width()).ok()?,
        usize::try_from(image.height()).ok()?,
    );
    let size = usize::try_from(px).ok()?;
    let longer = width.max(height).max(1);
    let fit = |side: usize| ((side * size + longer / 2) / longer).clamp(1, size.max(1));
    let (left, top) = ((size - fit(width)) / 2, (size - fit(height)) / 2);
    let columns = tents(width, fit(width));
    let rows = tents(height, fit(height));

    // Across first, and then down: each pass only looks along one axis.
    let mut across = vec![[0.0_f32; 4]; size * height];
    for (y, line) in source.chunks_exact(width * 4).enumerate() {
        for (x, (first, weights)) in columns.iter().enumerate() {
            let out = &mut across[y * size + left + x];
            for (pixel, weight) in line.as_chunks::<4>().0.iter().skip(*first).zip(weights) {
                for (sum, channel) in out.iter_mut().zip(pixel) {
                    *sum += f32::from(*channel) * weight;
                }
            }
        }
    }
    let mut pixels = Vec::with_capacity(size * size * 4);
    pixels.resize(top * size * 4, 0);
    for (first, weights) in &rows {
        for x in 0..size {
            let mut out = [0.0_f32; 4];
            for (y, weight) in (*first..).zip(weights) {
                for (sum, channel) in out.iter_mut().zip(across[y * size + x]) {
                    *sum += channel * weight;
                }
            }
            // The weights add up to one, so no channel passes the alpha it is
            // premultiplied with.
            pixels.extend(out.map(|channel| channel.round().clamp(0.0, 255.0) as u8));
        }
    }
    pixels.resize(size * size * 4, 0);
    Some(pixels)
}

/// The orientation in a JPEG's EXIF data, 1 to 8: how the picture has to be
/// turned or mirrored to be the right way up. `None` if it says nothing.
fn exif_orientation(jpeg: &[u8]) -> Option<u16> {
    let mut rest = jpeg.strip_prefix(b"\xff\xd8")?;
    let tiff = loop {
        // A marker, and the length of what follows, itself included. The data
        // of the picture is no such segment, and no EXIF comes after it.
        let (&[0xff, marker, high, low], _) = rest.split_first_chunk()? else {
            return None;
        };
        let end = 2 + usize::from(u16::from_be_bytes([high, low]));
        if marker == 0xda {
            return None;
        }
        let segment = rest.get(4..end)?;
        rest = &rest[end..];
        if marker == 0xe1
            && let Some(tiff) = segment.strip_prefix(b"Exif\0\0")
        {
            break tiff;
        }
    };
    let little = match tiff.get(..2)? {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let short = |at: usize| {
        let two = *tiff.get(at..)?.first_chunk()?;
        Some(if little {
            u16::from_le_bytes(two)
        } else {
            u16::from_be_bytes(two)
        })
    };
    let four = *tiff.get(4..)?.first_chunk()?;
    let directory = usize::try_from(if little {
        u32::from_le_bytes(four)
    } else {
        u32::from_be_bytes(four)
    })
    .ok()?;
    // Entries of twelve bytes: a tag, a type, a count, and here the value.
    (0..usize::from(short(directory)?))
        .map(|entry| directory + 2 + 12 * entry)
        .find(|&at| short(at) == Some(0x0112))
        .and_then(|at| short(at + 8))
        .filter(|orientation| (1..=8).contains(orientation))
}

/// The square that `pixels` are, `side` a side, turned and mirrored as
/// `orientation` says. Done to the finished icon, not to the photo, which has a
/// thousand times the pixels.
fn upright(pixels: Vec<u8>, side: i32, orientation: u16) -> Option<Vec<u8>> {
    if orientation == 1 {
        return Some(pixels);
    }
    let side = usize::try_from(side).ok()?;
    let last = side.checked_sub(1)?;
    let from = pixels.as_chunks::<4>().0;
    let mut out = Vec::with_capacity(pixels.len());
    for y in 0..side {
        for x in 0..side {
            let (x, y) = match orientation {
                2 => (last - x, y),
                3 => (last - x, last - y),
                4 => (x, last - y),
                5 => (y, x),
                6 => (y, last - x),
                7 => (last - y, last - x),
                _ => (last - y, x),
            };
            out.extend(from.get(y * side + x)?);
        }
    }
    Some(out)
}

/// For each of `to` pixels, the first of the `from` pixels it is made of and
/// the weight of that one and the ones after it, which add up to one.
fn tents(from: usize, to: usize) -> Vec<(usize, Vec<f32>)> {
    let ratio = from as f32 / to as f32;
    let reach = ratio.max(1.0);
    (0..to)
        .map(|index| {
            let centre = (index as f32 + 0.5) * ratio;
            let first = (centre - reach).floor().max(0.0) as usize;
            let end = ((centre + reach).ceil() as usize).min(from);
            let mut weights: Vec<f32> = (first..end)
                .map(|at| (1.0 - (at as f32 + 0.5 - centre).abs() / reach).max(0.0))
                .collect();
            let total: f32 = weights.iter().sum();
            for weight in &mut weights {
                *weight /= total;
            }
            (first, weights)
        })
        .collect()
}

/// `image`'s pixels as tightly packed premultiplied RGBA bytes, for a caller
/// that is not drawing with skia.
#[must_use]
pub fn premultiplied_rgba(image: &Image) -> Option<Vec<u8>> {
    let mut surface = Surface::new_raster_n32_premul(image.width(), image.height())?;
    {
        let mut canvas = surface.canvas();
        canvas.clear(Color::TRANSPARENT);
        canvas.draw_image(image, 0.0, 0.0, None);
    }
    Some(surface.pixels().to_vec())
}

#[cfg(test)]
mod tests {
    use super::{draw, pixel_size, read};
    use crate::Picture;
    use crate::Rgba;
    use crate::test_support::roots;
    use crate::{DirKind, IconFile, IconFormat, MAX_ICON_PX, Palette};
    use skia_rs_safe::canvas::Surface;
    use skia_rs_safe::codec::{Image, ImageInfo};
    use skia_rs_safe::core::{AlphaType, Color, ColorType};
    use std::path::PathBuf;

    fn render(file: &IconFile, size: u32, scale: u32, palette: &Palette) -> Option<Image> {
        let source = read(&file.path, file.format)?;
        let symbolic = crate::symbolic::is_symbolic(file);
        draw(&source, pixel_size(size, scale), symbolic)?.image(palette)
    }

    fn resample(image: &Image, side: i32) -> Option<Image> {
        let pixels = super::resample(image, side)?;
        crate::Picture::new(side, false, pixels)?.image(&test_palette())
    }

    fn rgba(r: u8, g: u8, b: u8) -> Rgba {
        Rgba {
            r: f32::from(r) / 255.0,
            g: f32::from(g) / 255.0,
            b: f32::from(b) / 255.0,
            a: 1.0,
        }
    }

    /// A palette whose four slots are all *different from the defaults*.
    ///
    /// Deliberately not `Palette::for_color`: these are the GNOME 42
    /// success/warning/error hexes, and the vendored Adwaita sheet this crate
    /// ships uses different ones (`theme::DEFAULT_SUCCESS` and friends; contract §10
    /// P7-D49). A test that reads a slot back therefore proves the slot was
    /// actually used, rather than that a default happened to match.
    fn test_palette() -> Palette {
        Palette {
            foreground: rgba(0x35, 0x84, 0xe4),
            success: rgba(0x26, 0xa2, 0x69),
            warning: rgba(0xcd, 0x93, 0x09),
            error: rgba(0xe0, 0x1b, 0x24),
        }
    }

    /// A decoded image's pixel, read the way every other paint test in this
    /// crate reads one: by drawing it onto a raster surface.
    fn pixel(image: &Image, x: i32, y: i32) -> Color {
        let mut surface =
            Surface::new_raster_n32_premul(image.width(), image.height()).expect("surface");
        {
            let mut canvas = surface.canvas();
            canvas.clear(Color::TRANSPARENT);
            canvas.draw_image(image, 0.0, 0.0, None);
        }
        surface
            .pixel_buffer()
            .get_pixel(x, y)
            .expect("pixel is inside the image")
    }

    fn file(relative: &str, format: IconFormat, symbolic: bool, kind: DirKind) -> IconFile {
        IconFile {
            path: roots()[0].join(relative),
            format,
            nominal_size: 16,
            scale: 1,
            symbolic,
            kind,
        }
    }

    // A PNG at its own size comes back untouched -- no resample, no colour
    // shift.
    // Mutation check: always go through the resampling surface and the
    // colour survives but `document-open.png`'s premultiplied bytes take a
    // needless round trip; assert the exact colour so a resample that
    // changed it would be caught.
    #[test]
    fn a_png_renders_at_its_native_size() {
        let image = render(
            &file(
                "MiniTheme/16x16/actions/document-open.png",
                IconFormat::Png,
                false,
                DirKind::Fixed { size: 16 },
            ),
            16,
            1,
            &test_palette(),
        )
        .expect("rendered");
        assert_eq!(image.width(), 16);
        assert_eq!(image.height(), 16);
        assert_eq!(pixel(&image, 8, 8), Color(0xFFFF_0000));
    }

    // And is scaled when the request is bigger, including for HiDPI: the
    // pixel size is `size * scale`.
    // Mutation check: ignore `scale` and the dimensions come back 16x16.
    #[test]
    fn a_png_is_resampled_to_the_requested_device_size() {
        let icon = file(
            "MiniTheme/16x16/actions/document-open.png",
            IconFormat::Png,
            false,
            DirKind::Fixed { size: 16 },
        );
        let image = render(&icon, 16, 2, &test_palette()).expect("rendered");
        assert_eq!(image.width(), 32);
        assert_eq!(image.height(), 32);
        assert_eq!(pixel(&image, 16, 16), Color(0xFFFF_0000));

        let image = render(&icon, 48, 1, &test_palette()).expect("rendered");
        assert_eq!(image.width(), 48);
        assert_eq!(pixel(&image, 24, 24), Color(0xFFFF_0000));
    }

    // An SVG is rendered through its viewBox into the requested container,
    // so a 16-unit document fills a 24px box exactly.
    // Mutation check: pass the document's own width/height as the container
    // and the image comes back 128px wide.
    #[test]
    fn an_svg_renders_into_the_requested_container() {
        let image = render(
            &file(
                "MiniTheme/scalable/actions/document-open.svg",
                IconFormat::Svg,
                false,
                DirKind::Scalable { min: 8, max: 512 },
            ),
            24,
            1,
            &test_palette(),
        )
        .expect("rendered");
        assert_eq!(image.width(), 24);
        assert_eq!(image.height(), 24);
        assert_eq!(pixel(&image, 12, 12), Color(0xFF1C_71D8));
    }

    // THE recolour pixel test the spec and the contract both ask for: the
    // symbolic icon under `color: #3584e4`, with its unclassed half taking
    // the foreground and its `.success` half taking the success slot --
    // through the whole parse/recolour/render path, not just the DOM.
    // Mutation check: skip the `recolour` call and both halves come back
    // #bebebe, the placeholder grey the fixture is authored in.
    #[test]
    fn a_symbolic_icon_is_recoloured_to_the_palette() {
        let image = render(
            &file(
                "MiniTheme/symbolic/actions/document-open-symbolic.svg",
                IconFormat::Svg,
                true,
                DirKind::Scalable { min: 8, max: 512 },
            ),
            16,
            1,
            &test_palette(),
        )
        .expect("rendered");
        assert_eq!(image.width(), 16);
        assert_eq!(pixel(&image, 4, 8), Color(0xFF35_84E4));
        assert_eq!(pixel(&image, 12, 8), Color(0xFF26_A269));
    }

    // A full-colour icon is drawn as authored: no recolouring at all.
    // Mutation check: recolour unconditionally and the SVG's #1c71d8 becomes
    // the palette foreground.
    #[test]
    fn a_non_symbolic_icon_is_never_recoloured() {
        let image = render(
            &file(
                "MiniTheme/scalable/actions/document-open.svg",
                IconFormat::Svg,
                false,
                DirKind::Scalable { min: 8, max: 512 },
            ),
            16,
            1,
            &test_palette(),
        )
        .expect("rendered");
        assert_eq!(pixel(&image, 8, 8), Color(0xFF1C_71D8));
    }

    // Every failure mode is `None`, never a panic: the caller falls through
    // to image-missing.
    // Mutation check: `unwrap()` any of the decodes and the first case
    // panics.
    #[test]
    fn every_undecodable_input_is_none_and_never_a_panic() {
        let palette = test_palette();
        let cases = [
            file(
                "MiniTheme/16x16/actions/broken.png",
                IconFormat::Png,
                false,
                DirKind::Fixed { size: 16 },
            ),
            file(
                "MiniTheme/16x16/actions/does-not-exist.png",
                IconFormat::Png,
                false,
                DirKind::Fixed { size: 16 },
            ),
            file(
                "MiniTheme/16x16/actions",
                IconFormat::Png,
                false,
                DirKind::Fixed { size: 16 },
            ),
            file(
                "MiniTheme/16x16/actions/broken.png",
                IconFormat::Svg,
                false,
                DirKind::Fixed { size: 16 },
            ),
            file(
                "MiniTheme/16x16/actions/document-open.png",
                IconFormat::Xpm,
                false,
                DirKind::Fixed { size: 16 },
            ),
        ];
        for icon in &cases {
            assert!(
                render(icon, 16, 1, &palette).is_none(),
                "{} rendered",
                icon.path.display()
            );
        }

        // Hostile geometry on a good file.
        let good = file(
            "MiniTheme/16x16/actions/document-open.png",
            IconFormat::Png,
            false,
            DirKind::Fixed { size: 16 },
        );
        for (size, scale) in [(0, 0), (0, 1), (1, 0), (u32::MAX, u32::MAX), (u32::MAX, 4)] {
            if let Some(image) = render(&good, size, scale, &palette) {
                assert!(image.width() >= 1 && image.width() <= MAX_ICON_PX as i32);
            }
        }

        // Truncated and garbage SVG text on disk.
        let dir = tempfile::tempdir().expect("tempdir");
        for (name, bytes) in [
            ("empty.svg", b"".as_slice()),
            ("truncated.svg", b"<svg><rect".as_slice()),
            ("nonsense.svg", b"\xff\xfe\x00\x01not xml".as_slice()),
            ("nosvg.svg", b"<html><body>hi</body></html>".as_slice()),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).expect("write");
            let icon = IconFile {
                path: path.clone(),
                format: IconFormat::Svg,
                nominal_size: 16,
                scale: 1,
                symbolic: false,
                kind: DirKind::Scalable { min: 8, max: 512 },
            };
            let _ = render(&icon, 16, 1, &palette);
        }
    }

    // Mutation check: open whatever is there, and this never ends.
    #[test]
    fn a_pipe_is_not_waited_for() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pipe = dir.path().join("pipe.svg");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.expect("mkfifo runs").success());
        assert!(super::read_icon_bytes(&pipe).is_none());
    }

    // The pixel size is `size * scale`, clamped into `1..=MAX_ICON_PX`.
    // Mutation check: drop the clamp and `pixel_size(u32::MAX, 4)`
    // overflows an i32.
    #[test]
    fn the_pixel_size_is_size_times_scale_clamped() {
        assert_eq!(pixel_size(16, 1), 16);
        assert_eq!(pixel_size(16, 2), 32);
        assert_eq!(pixel_size(0, 0), 1);
        assert_eq!(pixel_size(u32::MAX, u32::MAX), MAX_ICON_PX as i32);
        let _: PathBuf = roots()[0].clone();
    }

    /// Written here rather than kept as a fixture: what matters about it is
    /// what it leaves out.
    fn svg_file(body: &str) -> (tempfile::TempDir, IconFile) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("icon.svg");
        std::fs::write(&path, body).expect("write the icon");
        let icon = IconFile {
            path,
            format: IconFormat::Svg,
            nominal_size: 128,
            scale: 1,
            symbolic: false,
            kind: DirKind::Fixed { size: 128 },
        };
        (dir, icon)
    }

    // An icon with a size but no `viewBox`, as foot's is, is that size: a
    // border twelve units in is one pixel in at a tenth of it.
    // Mutation check: leave `view_box` unset and only the border's corner is
    // in the box, at its bottom right.
    #[test]
    fn an_svg_without_a_view_box_is_scaled_from_its_own_size() {
        let (_dir, icon) = svg_file(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="128" height="128">
                 <rect x="12" y="12" width="104" height="104" style="fill:#c0c0c0"/>
                 <g transform="matrix(0.5,0,0,0.5,32,32)">
                   <rect x="32" y="32" width="64" height="64" style="fill:#ff0000"/>
                 </g>
               </svg>"##,
        );
        for px in [16, 32, 128] {
            let image = render(&icon, px, 1, &test_palette()).expect("rendered");
            let at = |x: u32, y: u32| pixel(&image, (x * px / 128) as i32, (y * px / 128) as i32);
            assert_eq!(at(64, 64), Color(0xFFFF_0000), "the middle at {px}");
            for (x, y) in [(24, 24), (104, 24), (24, 104), (104, 104)] {
                assert_eq!(at(x, y), Color(0xFFC0_C0C0), "({x}, {y}) at {px}");
            }
            assert_eq!(at(0, 0), Color::TRANSPARENT, "the margin at {px}");
        }
    }

    /// Inkscape keeps the colours of a gradient in one of its own, and those that are painted with
    /// refer to that. mpv's icon is one such, and was a black disc.
    // Mutation check: go back to skia-rs 0.4.0, and all of it is black.
    #[test]
    fn a_gradient_can_have_the_colours_of_another_one() {
        let (_dir, icon) = svg_file(
            r##"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink"
                    width="64" height="64" viewBox="0 0 64 64">
                 <defs>
                   <linearGradient id="colours">
                     <stop offset="0" style="stop-color:#ff0000;stop-opacity:1"/>
                     <stop offset="1" style="stop-color:#0000ff;stop-opacity:1"/>
                   </linearGradient>
                   <linearGradient id="across" xlink:href="#colours" x1="0" y1="0" x2="64" y2="0"
                       gradientUnits="userSpaceOnUse"/>
                 </defs>
                 <rect width="64" height="64" style="fill:url(#across)"/>
               </svg>"##,
        );
        let image = render(&icon, 32, 1, &test_palette()).expect("rendered");
        let (left, right) = (pixel(&image, 1, 16), pixel(&image, 30, 16));
        assert!(left.red() > 200 && left.blue() < 50, "{left:?}");
        assert!(right.blue() > 200 && right.red() < 50, "{right:?}");
    }

    /// A document is scaled by its `viewBox`, or by a width and a height that
    /// are both there and absolute. Any other is as large as the box it is
    /// drawn in, and a unit in it is a pixel.
    // Mutation check: take the parsed size whichever way it was given, and
    // what lacks one is shrunk and what is in percent blown up; or ask for
    // only one of the two to be absolute.
    #[test]
    fn an_svg_is_scaled_only_from_a_whole_absolute_size() {
        let lengths = [
            (None, false),
            (Some("100%"), false),
            (Some("50%"), false),
            (Some("1.25em"), true),
            (Some("10vw"), false),
            (Some("wide"), false),
            (Some("20"), true),
            (Some("20px"), true),
            (Some(" 15pt "), true),
        ];
        let written = |name: &str, length: Option<&str>| {
            length.map_or(String::new(), |length| format!("{name}=\"{length}\""))
        };
        for (width, w_absolute) in lengths {
            for (height, h_absolute) in lengths {
                for view_box in ["", "viewBox=\"0 0 20 20\""] {
                    let size = [written("width", width), written("height", height)].join(" ");
                    let (_dir, icon) = svg_file(&format!(
                        r##"<svg xmlns="http://www.w3.org/2000/svg" {size} {view_box}>
                             <rect width="20" height="20" fill="#c0c0c0"/>
                             <rect x="5" y="5" width="10" height="10" fill="#ff0000"/>
                           </svg>"##
                    ));
                    let image = render(&icon, 40, 1, &test_palette()).expect("rendered");
                    let along = [2, 7, 12, 17, 22, 27, 32, 37];
                    let scaled = w_absolute && h_absolute || !view_box.is_empty();
                    let colour = |at: i32| match if scaled { at / 2 } else { at } {
                        5..15 => Color(0xFFFF_0000),
                        0..20 => Color(0xFFC0_C0C0),
                        _ => Color::TRANSPARENT,
                    };
                    assert_eq!(
                        along.map(|at| pixel(&image, at, at)),
                        along.map(colour),
                        "{size} {view_box}"
                    );
                }
            }
        }
    }

    /// A `size` px square, opaque white where `inked` says so.
    fn drawing(size: i32, inked: impl Fn(i32, i32) -> bool) -> Image {
        let mut pixels = Vec::new();
        for y in 0..size {
            for x in 0..size {
                pixels.extend(if inked(x, y) { [255; 4] } else { [0; 4] });
            }
        }
        let info = ImageInfo::new(size, size, ColorType::Rgba8888, AlphaType::Premul);
        Image::from_raster_data_owned(info, pixels, size as usize * 4).expect("image")
    }

    // Two pixels of three survive a nearest-pixel scale from 48 to 32, and
    // which ones is a matter of where a line happens to be.
    // Mutation check: go back to `draw_image_rect` and one line in three is
    // gone, and the others are as strong as before.
    #[test]
    fn a_thin_line_survives_being_scaled_down_wherever_it_is() {
        for line in 12..36 {
            for upright in [false, true] {
                let icon = drawing(48, |x, y| line == if upright { x } else { y });
                let small = resample(&icon, 32).expect("resampled");
                let ink: u32 = (0..32)
                    .map(|at| {
                        let (x, y) = if upright { (at, 16) } else { (16, at) };
                        u32::from(pixel(&small, x, y).alpha())
                    })
                    .sum();
                // Two thirds of a pixel wide is what it is now.
                assert!((165..=175).contains(&ink), "line {line} left {ink}");
            }
        }
    }

    #[test]
    fn resampling_neither_moves_nor_fades_what_is_solid() {
        for px in [1, 7, 16, 48, 100] {
            let solid = resample(&drawing(48, |_, _| true), px).expect("resampled");
            assert_eq!((solid.width(), solid.height()), (px, px));
            for at in [0, px / 2, px - 1] {
                assert_eq!(pixel(&solid, at, at), Color(0xFFFF_FFFF), "{at} of {px}");
            }
        }
        // Symmetric in, symmetric out.
        let half = resample(&drawing(48, |x, _| x < 24), 32).expect("resampled");
        for x in 0..16 {
            let (left, right) = (pixel(&half, x, 16), pixel(&half, 31 - x, 16));
            assert_eq!(u32::from(left.alpha()) + u32::from(right.alpha()), 255);
        }
    }

    // Mutation check: use `size` for both of `fit`'s results and the first
    // pixel is the image's.
    #[test]
    fn an_image_that_is_not_square_keeps_its_shape() {
        let solid = |width: i32, height: i32| {
            let info = ImageInfo::new(width, height, ColorType::Rgba8888, AlphaType::Premul);
            let row = usize::try_from(width).unwrap() * 4;
            let len = row * usize::try_from(height).unwrap();
            Image::from_raster_data_owned(info, vec![255; len], row).expect("an image")
        };
        let bare = Color::TRANSPARENT;
        for (width, height) in [(48, 24), (24, 48), (10, 5), (4096, 1)] {
            let image = resample(&solid(width, height), 16).expect("resampled");
            assert_eq!((image.width(), image.height()), (16, 16));
            let across = |along: i32, depth: i32| {
                if width > height {
                    pixel(&image, along, depth)
                } else {
                    pixel(&image, depth, along)
                }
            };
            for along in [0, 8, 15] {
                assert_eq!(across(along, 0), bare, "{width}x{height}");
                assert_eq!(across(along, 15), bare, "{width}x{height}");
                assert_eq!(across(along, 7), Color::WHITE, "{width}x{height}");
            }
        }
    }

    /// The file `name` holding `bytes`, drawn at 40x40.
    fn drawn(name: &str, bytes: &[u8]) -> Option<Picture> {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).expect("write");
        drawn_at(&path)
    }

    fn drawn_at(path: &std::path::Path) -> Option<Picture> {
        let ext = path.extension().and_then(|ext| ext.to_str());
        let format = ext.and_then(IconFormat::from_extension);
        draw(&read(path, format.unwrap_or(IconFormat::Png))?, 40, false)
    }

    /// A PNG of opaque pixels.
    fn png(width: i32, height: i32, rgba: &[u8]) -> Vec<u8> {
        use skia_rs_safe::codec::{ImageEncoder as _, PngEncoder};
        let info = ImageInfo::new(width, height, ColorType::Rgba8888, AlphaType::Premul);
        let image = Image::from_raster_data(&info, rgba, width as usize * 4).expect("whole");
        PngEncoder::new().encode_bytes(&image).expect("encode")
    }

    fn colour(picture: &Picture, x: u32, y: u32) -> [u8; 4] {
        let at = ((y * picture.side() as u32 + x) * 4) as usize;
        picture.bytes()[at..at + 4].try_into().expect("four bytes")
    }

    /// Mutation check: draw the image smaller without averaging, or at the top
    /// left, or stretch it.
    #[test]
    fn a_file_is_drawn_whole_and_centred_in_its_box() {
        // One white column in four, the rest black.
        let columns = (0..160 * 80).flat_map(|at| match at % 4 {
            0 => [255; 4],
            _ => [0, 0, 0, 255],
        });
        let wide = png(160, 80, &columns.collect::<Vec<u8>>());
        let small = png(1, 2, &[[9, 8, 7, 255]; 2].concat());
        let wide = drawn("wide.png", &wide).expect("draws");
        let small = drawn("small.png", &small).expect("draws");
        for at in 0..40 {
            assert_eq!(colour(&wide, at, 9), [0; 4]);
            // At either end there is less around it to average.
            if (1..39).contains(&at) {
                assert_eq!(colour(&wide, at, 10), [64, 64, 64, 255]);
                assert_eq!(colour(&wide, at, 29), [64, 64, 64, 255]);
            }
            assert_eq!(colour(&wide, at, 30), [0; 4]);
            assert_eq!(colour(&small, 9, at), [0; 4]);
            assert_eq!(colour(&small, 10, at), [9, 8, 7, 255]);
            assert_eq!(colour(&small, 29, at), [9, 8, 7, 255]);
            assert_eq!(colour(&small, 30, at), [0; 4]);
        }
    }

    /// 16x16: red, green, blue and white, a quarter each, in reading order.
    const QUARTERS_JPEG: &[u8] = &[
        0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46, 0x00, 0x01, 0x01, 0x00, 0x00,
        0x01, 0x00, 0x01, 0x00, 0x00, 0xff, 0xdb, 0x00, 0x43, 0x00, 0x14, 0x0e, 0x0f, 0x12, 0x0f,
        0x0d, 0x14, 0x12, 0x10, 0x12, 0x17, 0x15, 0x14, 0x18, 0x1e, 0x32, 0x21, 0x1e, 0x1c, 0x1c,
        0x1e, 0x3d, 0x2c, 0x2e, 0x24, 0x32, 0x49, 0x40, 0x4c, 0x4b, 0x47, 0x40, 0x46, 0x45, 0x50,
        0x5a, 0x73, 0x62, 0x50, 0x55, 0x6d, 0x56, 0x45, 0x46, 0x64, 0x88, 0x65, 0x6d, 0x77, 0x7b,
        0x81, 0x82, 0x81, 0x4e, 0x60, 0x8d, 0x97, 0x8c, 0x7d, 0x96, 0x73, 0x7e, 0x81, 0x7c, 0xff,
        0xdb, 0x00, 0x43, 0x01, 0x15, 0x17, 0x17, 0x1e, 0x1a, 0x1e, 0x3b, 0x21, 0x21, 0x3b, 0x7c,
        0x53, 0x46, 0x53, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c,
        0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c,
        0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c,
        0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0x7c, 0xff, 0xc0, 0x00, 0x11, 0x08, 0x00, 0x10,
        0x00, 0x10, 0x03, 0x01, 0x11, 0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01, 0xff, 0xc4, 0x00,
        0x16, 0x00, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x05, 0x06, 0x07, 0xff, 0xc4, 0x00, 0x14, 0x10, 0x01, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xc4,
        0x00, 0x17, 0x01, 0x00, 0x03, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x05, 0x06, 0x07, 0x04, 0xff, 0xc4, 0x00, 0x14, 0x11, 0x01, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0xff, 0xda, 0x00, 0x0c, 0x03, 0x01, 0x00, 0x02, 0x11, 0x03, 0x11, 0x00, 0x3f, 0x00, 0x28,
        0x3c, 0xe0, 0x78, 0x3d, 0x26, 0x47, 0x2a, 0x06, 0x16, 0xb6, 0x4f, 0x68, 0x7f, 0xff, 0xd9,
    ];

    /// `jpeg` with EXIF data that has `entries` before the orientation.
    fn with_orientation(jpeg: &[u8], orientation: u16, little: bool, entries: u16) -> Vec<u8> {
        let short = |v: u16| {
            if little {
                v.to_le_bytes()
            } else {
                v.to_be_bytes()
            }
        };
        let long = |v: u32| {
            if little {
                v.to_le_bytes()
            } else {
                v.to_be_bytes()
            }
        };
        let mut tiff = if little {
            b"II".to_vec()
        } else {
            b"MM".to_vec()
        };
        tiff.extend(short(42));
        tiff.extend(long(10));
        tiff.extend([0, 0]);
        tiff.extend(short(entries + 1));
        for tag in (0..entries).map(|at| 0x0100 + at).chain([0x0112]) {
            tiff.extend(short(tag));
            tiff.extend(short(3));
            tiff.extend(long(1));
            // What the others say would be another orientation.
            let value = if tag == 0x0112 { orientation } else { 9 };
            tiff.extend(short(value));
            tiff.extend([0, 0]);
        }
        let mut out = jpeg[..2].to_vec();
        out.extend([0xff, 0xe1]);
        out.extend((tiff.len() as u16 + 8).to_be_bytes());
        out.extend(b"Exif\0\0");
        out.extend(tiff);
        out.extend(&jpeg[2..]);
        out
    }

    /// Mutation check: swap any two arms of `upright`, or have
    /// `exif_orientation` read one byte order only, or the first entry.
    #[test]
    fn a_photo_is_drawn_the_way_up_it_was_taken() {
        // The colours of the corners, in reading order, as they have to be.
        let corners = |bytes: &[u8]| {
            let photo = drawn("photo.jpg", bytes).expect("draws");
            [(9, 9), (30, 9), (9, 30), (30, 30)].map(|(x, y)| {
                let [r, g, b, _] = colour(&photo, x, y);
                match (r > 128, g > 128, b > 128) {
                    (true, false, false) => 'r',
                    (false, true, false) => 'g',
                    (false, false, true) => 'b',
                    (true, true, true) => 'w',
                    other => panic!("{other:?}"),
                }
            })
        };
        assert_eq!(corners(QUARTERS_JPEG), ['r', 'g', 'b', 'w']);
        for (orientation, expected) in [
            (0, "rgbw"),
            (1, "rgbw"),
            (2, "grwb"),
            (3, "wbgr"),
            (4, "bwrg"),
            (5, "rbgw"),
            (6, "brwg"),
            (7, "wgbr"),
            (8, "gwrb"),
            (9, "rgbw"),
        ] {
            for little in [true, false] {
                let photo = with_orientation(QUARTERS_JPEG, orientation, little, 3);
                let seen: String = corners(&photo).iter().collect();
                assert_eq!(seen, expected, "{orientation} {little}");
            }
        }
    }

    /// The EXIF data is as untrusted as the rest of the file.
    #[test]
    fn exif_data_that_is_cut_short_or_wrong_says_nothing() {
        let good = with_orientation(QUARTERS_JPEG, 6, true, 3);
        assert_eq!(super::exif_orientation(&good), Some(6));
        let end = 2 + 4 + 6 + 12 + 4 * 12;
        for len in 0..end {
            assert_eq!(super::exif_orientation(&good[..len]), None, "{len}");
        }
        for at in 0..end {
            for byte in [0, 1, 0x7f, 0xff] {
                let mut bad = good.clone();
                bad[at] = byte;
                let read = super::exif_orientation(&bad);
                assert!(read.is_none_or(|o| (1..=8).contains(&o)), "{at} {byte}");
            }
        }
        assert_eq!(super::exif_orientation(QUARTERS_JPEG), None);
    }

    /// A 1x1 GIF and a 1x1 lossless WebP.
    const GIF_1X1: &[u8] = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\xff\xff\xff\x00\x00\x00!\xf9\x04\x01\x00\x00\x00\x00,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02D\x01\x00;";
    const WEBP_1X1: &[u8] = &[
        0x52, 0x49, 0x46, 0x46, 0x1a, 0x00, 0x00, 0x00, 0x57, 0x45, 0x42, 0x50, 0x56, 0x50, 0x38,
        0x4c, 0x0d, 0x00, 0x00, 0x00, 0x2f, 0x00, 0x00, 0x00, 0x10, 0x07, 0x10, 0x11, 0x11, 0x88,
        0x88, 0xfe, 0x07, 0x00,
    ];

    #[test]
    fn gif_and_webp_files_decode() {
        for (name, bytes) in [("icon.gif", GIF_1X1), ("icon.webp", WEBP_1X1)] {
            assert!(drawn(name, bytes).is_some(), "{name} decodes");
        }
    }

    /// Mutation check: go by the extension alone, or take any XML for one.
    #[test]
    fn an_svg_needs_no_extension() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1 1">
                        <rect width="1" height="1" fill="#ff0000"/></svg>"##;
        for start in [
            "",
            "\u{feff}",
            "\n ",
            "<?xml version='1.0'?>\n<!-- icon -->",
        ] {
            for name in ["app-icon-Xa91", "icon.tmp"] {
                let image = drawn(name, format!("{start}{svg}").as_bytes()).expect("draws");
                assert_eq!(colour(&image, 20, 20), [0xFF, 0, 0, 0xFF], "{start:?}");
            }
        }
        for other in ["<html>an svg</html>", "about <svg>", "<", ""] {
            assert!(!super::is_svg(other.as_bytes()), "{other:?}");
        }
    }

    /// Mutation check: leave out either check of `is_file`, or the size limit.
    #[test]
    fn a_missing_or_undecodable_file_is_none() {
        let none = |path: &std::path::Path| drawn_at(path).is_none();
        assert!(none("/nonexistent/icon.png".as_ref()));
        assert!(none("/dev/zero".as_ref()));
        assert!(drawn("junk.png", b"not an image").is_none());
        assert!(drawn("junk.svg", b"not an svg").is_none());
        let dir = tempfile::tempdir().expect("temp dir");
        // A FIFO with no writer must not block the caller.
        let fifo = dir.path().join("fifo.png");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status();
        assert!(made.expect("mkfifo runs").success());
        assert!(none(&fifo));
        // A good image, but for its size.
        let mut large = png(1, 1, &[255; 4]);
        assert!(drawn("large.png", &large).is_some());
        // As large as a good camera's photos.
        large.resize(20 * 1024 * 1024, 0);
        assert!(drawn("large.png", &large).is_some());
        large.resize(super::MAX_FILE as usize + 1, 0);
        assert!(drawn("large.png", &large).is_none());
    }
}
