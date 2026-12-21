//! Every image file this crate decodes goes through [`decode`], and every SVG
//! document another process names through [`tame_svg`].
//!
//! A few bytes can declare an enormous image, and a decoder that believes
//! them allocates for it before it reads a pixel: past what the machine has,
//! that aborts the whole process. So each format on the list below has every
//! size its decoder allocates from read, and held to a [`Bounds`], first;
//! anything not on the list is refused.
//!
//! | Format | What the decoder allocates from | Checked here |
//! |---|---|---|
//! | PNG | `IHDR` (the pixels, and a line at a time). An APNG frame may not exceed it. The ICC profile inflates to at most 64 MiB, the `png` crate's own limit | `IHDR` |
//! | JPEG | the frame header (`SOF`): pixels, planes, coefficients | the frame header, read by the decoder's own parser |
//! | GIF | the logical screen; each frame's own size, which the `gif` crate limits to 50 MB | the logical screen |
//! | WebP | the canvas; an extended file's inner `VP8` header, which it compares with the canvas only after decoding | both, the first animation frame's included |
//! | BMP | its header, once the file is seen to hold that many pixels | its header |
//! | ICO | the embedded PNG or BMP's own header, whatever the directory says | that header |

use skia_rs_safe::codec::{Image, ImageInfo};
use skia_rs_safe::core::{AlphaType, ColorType};
use skia_rs_safe::svg::{SvgDom, SvgNode, SvgNodeKind, apply_stylesheet};

use crate::icons::MAX_ICON_PX;
use crate::icons::symbolic::MAX_SVG_DEPTH;

/// The largest side a source image from another process may have before it is
/// scaled down. Its pixels often come from outside (a notification's
/// `image-data`, an icon file it names), so the size is bounded before
/// anything is allocated: by side, and by [`MAX_SOURCE_PIXELS`] in all.
pub const MAX_SOURCE_SIDE: u32 = 8192;

/// The most pixels a source image may have (64 MiB as RGBA).
pub const MAX_SOURCE_PIXELS: u64 = 16 * 1024 * 1024;

/// Whether a `width` x `height` source from another process is within the
/// bounds this crate decodes.
#[must_use]
pub fn source_fits(width: u32, height: u32) -> bool {
    Bounds::UNTRUSTED.fit(width, height)
}

/// The largest image a caller will have decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Bounds {
    side: u32,
    pixels: u64,
}

impl Bounds {
    /// For a file another process names ([`source_fits`]).
    pub(crate) const UNTRUSTED: Bounds = Bounds {
        side: MAX_SOURCE_SIDE,
        pixels: MAX_SOURCE_PIXELS,
    };

    /// For a file the user or the application chose: far past any photo or
    /// wallpaper (128 megapixels, 512 MiB as RGBA), yet short of what a
    /// damaged header can declare.
    pub(crate) const CHOSEN: Bounds = Bounds {
        side: 32_768,
        pixels: 128 * 1024 * 1024,
    };

    /// For an icon theme's file.
    pub(crate) const ICON: Bounds = Bounds {
        side: MAX_ICON_PX,
        pixels: MAX_ICON_PX as u64 * MAX_ICON_PX as u64,
    };

    /// Whether a `width` x `height` image is within these bounds.
    pub(crate) fn fit(self, width: u32, height: u32) -> bool {
        width > 0
            && height > 0
            && width <= self.side
            && height <= self.side
            && u64::from(width) * u64::from(height) <= self.pixels
    }
}

/// The formats decoded, told apart by their first bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Png,
    Jpeg,
    Gif,
    WebP,
    Bmp,
    Ico,
}

const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

impl Format {
    fn of(bytes: &[u8]) -> Option<Format> {
        if bytes.starts_with(&PNG_MAGIC) {
            Some(Format::Png)
        } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
            Some(Format::Jpeg)
        } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
            Some(Format::Gif)
        } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
            Some(Format::WebP)
        } else if bytes.starts_with(b"BM") {
            Some(Format::Bmp)
        } else if bytes.starts_with(&[0, 0, 1, 0]) {
            Some(Format::Ico)
        } else {
            None
        }
    }
}

/// Decode an image file (PNG, JPEG, GIF, WebP, BMP or ICO; an animation's
/// first frame). `None` for any other format, a damaged file, or one that
/// declares an image past `bounds` anywhere its decoder allocates for it.
pub(crate) fn decode(bytes: &[u8], bounds: Bounds) -> Option<Image> {
    match admitted(bytes, bounds)? {
        Format::WebP => decode_webp(bytes, bounds),
        _ => skia_rs_safe::codec::decode_image(bytes).ok(),
    }
}

/// The format of `bytes`, if every size its decoder allocates from is within
/// `bounds`: all that [`decode`] checks before a decoder runs.
fn admitted(bytes: &[u8], bounds: Bounds) -> Option<Format> {
    let format = Format::of(bytes)?;
    let (width, height) = declared_size(format, bytes)?;
    let fits =
        bounds.fit(width, height) && (format != Format::WebP || webp_inner_fits(bytes, bounds));
    fits.then_some(format)
}

/// The size of the image in `bytes`, from its headers alone.
fn declared_size(format: Format, bytes: &[u8]) -> Option<(u32, u32)> {
    match format {
        Format::Png => png_size(bytes),
        Format::Jpeg => jpeg_size(bytes),
        Format::Gif => Some((u32::from(le16(bytes, 6)?), u32::from(le16(bytes, 8)?))),
        Format::WebP => webp_canvas(bytes),
        Format::Bmp => {
            // The height is negative for a top-down image.
            let (w, h) = (le32(bytes, 18)?, le32(bytes, 22)?);
            Some((
                u32::try_from(w.cast_signed()).ok()?,
                h.cast_signed().unsigned_abs(),
            ))
        }
        Format::Ico => ico_embedded_size(bytes),
    }
}

fn le16(bytes: &[u8], at: usize) -> Option<u16> {
    let end = at.checked_add(2)?;
    Some(u16::from_le_bytes(bytes.get(at..end)?.try_into().ok()?))
}

fn le24(bytes: &[u8], at: usize) -> Option<u32> {
    let end = at.checked_add(3)?;
    let b = bytes.get(at..end)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], 0]))
}

fn le32(bytes: &[u8], at: usize) -> Option<u32> {
    let end = at.checked_add(4)?;
    Some(u32::from_le_bytes(bytes.get(at..end)?.try_into().ok()?))
}

/// A PNG's size from its IHDR, which the format requires to be the first
/// chunk (the decoder refuses any other). `None` when the first chunk is
/// not an IHDR, rather than trusting bytes that are not one.
fn png_size(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.get(12..16)? != b"IHDR" {
        return None;
    }
    let be32 = |at: usize| Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
    Some((be32(16)?, be32(20)?))
}

/// A JPEG's size as the decoder itself finds it. A second parser, walking the
/// markers a little differently, could be shown one frame header while the
/// decoder allocates for another.
fn jpeg_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let mut decoder = jpeg_decoder::Decoder::new(bytes);
    decoder.read_info().ok()?;
    let info = decoder.info()?;
    Some((u32::from(info.width), u32::from(info.height)))
}

/// The size of the image an ICO's decoder will actually decode.
///
/// The directory lists each entry as at most 256x256, but the decoder then
/// decodes the embedded PNG or BMP at whatever size *its* header declares,
/// allocating for it before reading a pixel: a 16x16 entry can hold a PNG
/// whose IHDR claims 65536x65536. So this picks the entry the codec picks
/// (the largest listed, the first on a tie) and reads the embedded header.
/// `None` for anything the decoder would not accept or this cannot read.
fn ico_embedded_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let count = usize::from(le16(bytes, 4)?);
    let side = |b: u8| if b == 0 { 256 } else { u32::from(b) };
    let mut best: Option<(usize, u32)> = None;
    for i in 0..count {
        let entry = 6 + i * 16;
        if entry + 16 > bytes.len() {
            break;
        }
        let area = side(bytes[entry]) * side(bytes[entry + 1]);
        if best.is_none_or(|(_, b)| area > b) {
            best = Some((entry, area));
        }
    }
    let (entry, _) = best?;
    let size = usize::try_from(le32(bytes, entry + 8)?).ok()?;
    let offset = usize::try_from(le32(bytes, entry + 12)?).ok()?;
    let image = bytes.get(offset..offset.checked_add(size)?)?;
    // The codec tells a PNG by its first four bytes.
    if image.starts_with(&PNG_MAGIC[..4]) {
        return png_size(image);
    }
    // A BITMAPINFOHEADER without the file header; its height counts the
    // colour bitmap and the AND mask, so the image is half of it.
    if le32(image, 0)? < 40 {
        return None;
    }
    let (w, h) = (le32(image, 4)?.cast_signed(), le32(image, 8)?.cast_signed());
    if w <= 0 || h <= 0 {
        return None;
    }
    Some((w.unsigned_abs(), (h.unsigned_abs() / 2).max(1)))
}

/// Where a WebP file's first chunk starts, after the RIFF header.
const WEBP_FIRST_CHUNK: usize = 12;

/// The chunk starting at `at`: its name, where its payload starts, and where
/// the chunk after it does.
fn webp_chunk(bytes: &[u8], at: usize) -> Option<(&[u8], usize, usize)> {
    let name = bytes.get(at..at.checked_add(4)?)?;
    let size = le32(bytes, at + 4)?;
    let payload = at + 8;
    let padded = usize::try_from(size.saturating_add(size & 1)).ok()?;
    Some((name, payload, payload.checked_add(padded)?))
}

/// The size in a lossy (`VP8 `) bitstream's own header.
fn vp8_size(bytes: &[u8], payload: usize) -> Option<(u32, u32)> {
    let side = |at: usize| Some(u32::from(le16(bytes, at)? & 0x3FFF));
    Some((side(payload + 6)?, side(payload + 8)?))
}

/// A WebP file's canvas: the size of its image, or of its animation.
fn webp_canvas(bytes: &[u8]) -> Option<(u32, u32)> {
    let (name, payload, _) = webp_chunk(bytes, WEBP_FIRST_CHUNK)?;
    match name {
        b"VP8 " => vp8_size(bytes, payload),
        b"VP8L" => {
            let header = le32(bytes, payload + 1)?;
            Some(((header & 0x3FFF) + 1, (header >> 14 & 0x3FFF) + 1))
        }
        b"VP8X" => Some((le24(bytes, payload + 4)? + 1, le24(bytes, payload + 7)? + 1)),
        _ => None,
    }
}

/// Whether every lossy bitstream the decoder may pick in an extended WebP is
/// within `bounds`.
///
/// It decodes one at the size in the bitstream's own header, and compares
/// that with the canvas (or the animation frame) only afterwards: a 16x16
/// canvas can hold a 16383x16383 bitstream. A lossless one is compared
/// first, so the canvas bounds it. The chunks are walked as the decoder walks
/// them, a frame's included, and past the file's declared end.
fn webp_inner_fits(bytes: &[u8], bounds: Bounds) -> bool {
    let Some((b"VP8X", _, mut at)) = webp_chunk(bytes, WEBP_FIRST_CHUNK) else {
        // A simple file: the bitstream's size is the canvas.
        return true;
    };
    let mut first_frame = true;
    while let Some((name, payload, next)) = webp_chunk(bytes, at) {
        match name {
            b"VP8 " => {
                if !vp8_size(bytes, payload).is_some_and(|(w, h)| bounds.fit(w, h)) {
                    return false;
                }
            }
            b"ANMF" if first_frame => {
                first_frame = false;
                if !webp_frame_fits(bytes, payload) {
                    return false;
                }
            }
            _ => {}
        }
        at = next;
    }
    true
}

/// Whether a lossy bitstream in the animation frame at `payload` is the size
/// the frame says. The decoder holds the frame to the canvas; where the frame
/// has an alpha chunk it never compares the bitstream with either, and reads
/// out of range.
fn webp_frame_fits(bytes: &[u8], payload: usize) -> bool {
    let side = |at: usize| Some(le24(bytes, at)? + 1);
    let (Some(width), Some(height)) = (side(payload + 6), side(payload + 9)) else {
        return false;
    };
    // The frame's alpha chunk, if it has one, and its bitstream.
    let mut at = payload + 16;
    for _ in 0..2 {
        let Some((name, payload, next)) = webp_chunk(bytes, at) else {
            break;
        };
        if name == b"VP8 " && vp8_size(bytes, payload) != Some((width, height)) {
            return false;
        }
        at = next;
    }
    true
}

/// A WebP file, its first frame for an animation. `skia-rs`'s codec would
/// need the C libwebp for it.
fn decode_webp(bytes: &[u8], bounds: Bounds) -> Option<Image> {
    let mut decoder = image_webp::WebPDecoder::new(std::io::Cursor::new(bytes)).ok()?;
    let (width, height) = decoder.dimensions();
    if !bounds.fit(width, height) {
        return None;
    }
    let mut buf = vec![0u8; decoder.output_buffer_size()?];
    decoder.read_image(&mut buf).ok()?;
    let rgba = if decoder.has_alpha() {
        buf
    } else {
        buf.as_chunks::<3>()
            .0
            .iter()
            .flat_map(|&[r, g, b]| [r, g, b, 0xff])
            .collect()
    };
    let info = ImageInfo::new(
        i32::try_from(width).ok()?,
        i32::try_from(height).ok()?,
        ColorType::Rgba8888,
        AlphaType::Unpremul,
    );
    Image::from_raster_data_owned(info, rgba, width as usize * 4)
}

/// The most drawing one SVG document from another process may ask for: its
/// elements, path segments and characters, each counted as often as `<use>`
/// and `clip-path` repeat it. Thousands of times a detailed icon.
const MAX_SVG_WORK: usize = 1_000_000;

/// Make an SVG document from another process safe to render, or refuse it.
///
/// The renderer trusts a document in ways a file of a hundred bytes can
/// exploit, so this refuses:
/// - an `<image>`: an embedded one is decoded with no check of what it
///   declares (see [`decode`]), an external one is never drawn;
/// - a `<use>` of anything but an element of the document;
/// - `<use>` elements that multiply (ten of a group of ten of a group...) or
///   nest past what the renderer's stack holds, and a stylesheet too long to
///   match against every element.
///
/// Dashes are dropped, and the stroke drawn solid: the dasher splits a line
/// into as many pieces as its length holds dashes, without end when a dash is
/// too short to advance along it.
pub(crate) fn tame_svg(mut dom: SvgDom) -> Option<SvgDom> {
    if dom.stylesheet.rules.len() > MAX_SVG_WORK / count(&dom.root) {
        return None;
    }
    // Resolve the styles now, as the renderer would: they can set a dash too.
    let sheet = std::mem::take(&mut dom.stylesheet);
    apply_stylesheet(&mut dom, &sheet);
    let mut stack = vec![&mut dom.root];
    while let Some(node) = stack.pop() {
        match &node.kind {
            SvgNodeKind::Image(_) => return None,
            SvgNodeKind::Use(href) if !href.starts_with('#') => return None,
            _ => {}
        }
        node.attributes.remove("style");
        node.attributes.remove("stroke-dasharray");
        stack.extend(&mut node.children);
    }
    work_fits(&dom.root).then_some(dom)
}

fn count(root: &SvgNode) -> usize {
    let mut nodes = 0;
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        nodes += 1;
        stack.extend(&node.children);
    }
    nodes
}

/// Whether rendering `root` stays within [`MAX_SVG_WORK`] and
/// [`MAX_SVG_DEPTH`], walking it as the renderer does.
fn work_fits(root: &SvgNode) -> bool {
    // The last element with an id is the one a reference finds.
    let mut ids = std::collections::HashMap::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if let Some(id) = &node.id {
            ids.insert(id.as_str(), node);
        }
        // Reversed, so nodes are visited in document order.
        stack.extend(node.children.iter().rev());
    }
    let mut work = 0usize;
    let mut stack = vec![(root, 1usize)];
    while let Some((node, depth)) = stack.pop() {
        let own = match &node.kind {
            SvgNodeKind::Path(path) => path.verb_count(),
            SvgNodeKind::Polyline(points) | SvgNodeKind::Polygon(points) => points.len(),
            SvgNodeKind::Text(text) => text.content.len(),
            _ => 0,
        };
        work = work.saturating_add(own + 1);
        if work > MAX_SVG_WORK || depth > MAX_SVG_DEPTH {
            return false;
        }
        if let SvgNodeKind::Use(href) = &node.kind
            && let Some(used) = ids.get(href.trim_start_matches('#'))
        {
            stack.push((used, depth + 1));
        }
        if let Some(clip) = node.attributes.get("clip-path").and_then(|clip| {
            let id = clip.trim().trim_start_matches("url(").trim_end_matches(')');
            ids.get(id.trim_matches(['"', '\'']).trim_start_matches('#'))
        }) {
            stack.extend(clip.children.iter().map(|child| (child, depth + 1)));
        }
        if !matches!(node.kind, SvgNodeKind::Defs | SvgNodeKind::ClipPath(_)) {
            stack.extend(node.children.iter().map(|child| (child, depth + 1)));
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_header(width: u32, height: u32) -> Vec<u8> {
        let mut png = PNG_MAGIC.to_vec();
        png.extend(13u32.to_be_bytes());
        let mut ihdr = b"IHDR".to_vec();
        ihdr.extend(width.to_be_bytes());
        ihdr.extend(height.to_be_bytes());
        ihdr.extend([8, 0, 0, 0, 0]);
        png.extend(&ihdr);
        png.extend(crc32(&ihdr).to_be_bytes());
        // An empty IDAT, so the decoder gets as far as allocating.
        png.extend(0u32.to_be_bytes());
        png.extend(b"IDAT");
        png.extend(crc32(b"IDAT").to_be_bytes());
        png
    }

    fn crc32(bytes: &[u8]) -> u32 {
        !bytes.iter().fold(!0u32, |crc, &byte| {
            (0..8).fold(crc ^ u32::from(byte), |crc, _| {
                (crc >> 1) ^ (0xEDB8_8320 & 0u32.wrapping_sub(crc & 1))
            })
        })
    }

    fn ico(side: u8, image: &[u8]) -> Vec<u8> {
        let mut ico = vec![0, 0, 1, 0, 1, 0, side, side, 0, 0, 1, 0, 32, 0];
        ico.extend((image.len() as u32).to_le_bytes());
        ico.extend(22u32.to_le_bytes());
        ico.extend(image);
        ico
    }

    fn chunk(name: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = name.to_vec();
        out.extend((payload.len() as u32).to_le_bytes());
        out.extend(payload);
        out.resize(out.len().next_multiple_of(2), 0);
        out
    }

    fn riff(chunks: &[Vec<u8>]) -> Vec<u8> {
        let mut body = b"WEBP".to_vec();
        body.extend(chunks.concat());
        let mut out = b"RIFF".to_vec();
        out.extend((body.len() as u32).to_le_bytes());
        out.extend(body);
        out
    }

    fn vp8x(flags: u8, side: u32) -> Vec<u8> {
        let mut payload = vec![flags, 0, 0, 0];
        payload.extend(&(side - 1).to_le_bytes()[..3]);
        payload.extend(&(side - 1).to_le_bytes()[..3]);
        chunk(b"VP8X", &payload)
    }

    /// A lossy bitstream's header, and nothing it can decode after it.
    fn vp8(width: u16, height: u16) -> Vec<u8> {
        let mut payload = vec![0x10, 0, 0, 0x9d, 0x01, 0x2a];
        payload.extend(width.to_le_bytes());
        payload.extend(height.to_le_bytes());
        payload.extend([0; 16]);
        chunk(b"VP8 ", &payload)
    }

    fn anmf(side: u32, inner: &[Vec<u8>]) -> Vec<u8> {
        let mut payload = vec![0; 6];
        payload.extend(&(side - 1).to_le_bytes()[..3]);
        payload.extend(&(side - 1).to_le_bytes()[..3]);
        payload.extend([0; 4]);
        payload.extend(inner.concat());
        chunk(b"ANMF", &payload)
    }

    /// Refusals are asserted on [`admitted`], not on [`decode`]: the crafted
    /// files hold no image, so a decoder let loose on one fails as well, only
    /// after allocating for it.
    fn size(bytes: &[u8]) -> Option<(u32, u32)> {
        declared_size(Format::of(bytes)?, bytes)
    }

    #[test]
    fn a_png_header_past_the_bounds_is_refused_before_decoding() {
        // 4,000,000 x 2,000,000,000: the codec would allocate 8 PB for it,
        // and abort.
        let bomb = png_header(4_000_000, 2_000_000_000);
        assert_eq!(size(&bomb), Some((4_000_000, 2_000_000_000)));
        assert_eq!(admitted(&bomb, Bounds::CHOSEN), None);
        // A PNG whose first chunk is not IHDR is not sized at all.
        let mut odd = PNG_MAGIC.to_vec();
        odd.extend([0, 0, 0, 13]);
        odd.extend(b"tEXt");
        odd.extend([0; 13]);
        assert_eq!(size(&odd), None);
    }

    #[test]
    fn a_jpeg_is_sized_by_the_frame_header_its_decoder_reads() {
        let sof = |side: u16| {
            let mut out = vec![0xFF, 0xC0, 0, 11, 8];
            out.extend(side.to_be_bytes());
            out.extend(side.to_be_bytes());
            out.extend([1, 1, 0x11, 0]);
            out
        };
        let mut plain = vec![0xFF, 0xD8];
        plain.extend(sof(65_500));
        assert_eq!(size(&plain), Some((65_500, 65_500)));
        assert_eq!(admitted(&plain, Bounds::CHOSEN), None);

        let real = skia_rs_safe::codec::Image::from_color(24, 16, 0xff00_00ff).expect("image");
        let jpeg = {
            use skia_rs_safe::codec::{ImageEncoder as _, JpegEncoder};
            JpegEncoder::default().encode_bytes(&real).expect("encode")
        };
        assert_eq!(size(&jpeg), Some((24, 16)));
        let image = decode(&jpeg, Bounds::UNTRUSTED).expect("a JPEG decodes");
        assert_eq!((image.width(), image.height()), (24, 16));
    }

    #[test]
    fn a_gif_is_bounded_by_its_screen_and_its_frame() {
        // A 1x1 GIF; its screen is at 6, its frame's size at 32.
        let gif: &[u8] = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\xff\xff\xff\x00\x00\x00!\xf9\x04\x01\x00\x00\x00\x00,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02D\x01\x00;";
        assert!(decode(gif, Bounds::UNTRUSTED).is_some());
        let mut screen = gif.to_vec();
        screen[6..10].fill(0xff);
        assert_eq!(size(&screen), Some((65_535, 65_535)));
        assert_eq!(admitted(&screen, Bounds::UNTRUSTED), None);
        // A frame larger than the screen is held to the decoder's own limit.
        let mut frame = gif.to_vec();
        frame[32..36].fill(0xff);
        assert_eq!(size(&frame), Some((1, 1)));
        assert!(decode(&frame, Bounds::UNTRUSTED).is_none());
    }

    #[test]
    fn a_bmp_header_past_the_bounds_is_refused() {
        let mut bmp = b"BM".to_vec();
        bmp.resize(54, 0);
        bmp[14] = 40;
        bmp[18..22].copy_from_slice(&40_000i32.to_le_bytes());
        bmp[22..26].copy_from_slice(&(-2i32).to_le_bytes());
        assert_eq!(size(&bmp), Some((40_000, 2)), "a top-down image");
        assert_eq!(admitted(&bmp, Bounds::CHOSEN), None);
        bmp[18..22].copy_from_slice(&i32::MIN.to_le_bytes());
        assert_eq!(size(&bmp), None);
    }

    #[test]
    fn an_ico_is_sized_by_the_image_it_embeds_not_its_directory() {
        // The directory says 16x16; the PNG it points at, 65536x65536.
        let bomb = ico(16, &png_header(65_536, 65_536));
        assert_eq!(size(&bomb), Some((65_536, 65_536)));
        assert_eq!(admitted(&bomb, Bounds::CHOSEN), None);

        // The embedded-BMP form: a BITMAPINFOHEADER whose height counts the
        // AND mask, so 64x(2*48) is a 64x48 image.
        let mut bmp = 40u32.to_le_bytes().to_vec();
        bmp.extend(64i32.to_le_bytes());
        bmp.extend(96i32.to_le_bytes());
        bmp.resize(40, 0);
        assert_eq!(size(&ico(64, &bmp)), Some((64, 48)));
    }

    #[test]
    fn a_webp_canvas_past_the_bounds_is_refused() {
        // A lossless header's largest: 16384x16384.
        let lossless = riff(&[chunk(b"VP8L", &[0x2f, 0xff, 0xff, 0xff, 0x0f, 0, 0, 0])]);
        assert_eq!(size(&lossless), Some((16_384, 16_384)));
        assert_eq!(admitted(&lossless, Bounds::UNTRUSTED), None);
        let lossy = riff(&[vp8(16_383, 16_383)]);
        assert_eq!(size(&lossy), Some((16_383, 16_383)));
        assert_eq!(admitted(&lossy, Bounds::UNTRUSTED), None);
        let extended = riff(&[vp8x(0, 1 << 24), vp8(16, 16)]);
        assert_eq!(size(&extended), Some((1 << 24, 1 << 24)));
        assert_eq!(admitted(&extended, Bounds::CHOSEN), None);
    }

    /// The decoder allocates about 400 MB for each of these, for a canvas of
    /// 16x16, before it finds them inconsistent.
    ///
    /// Mutation check: have `webp_inner_fits` return `true`.
    #[test]
    fn a_webp_bitstream_larger_than_its_canvas_is_refused_before_decoding() {
        const ANIMATED: u8 = 0b10;
        let fits = |bytes: &[u8]| admitted(bytes, Bounds::UNTRUSTED).is_some();
        let alpha = || chunk(b"ALPH", &[0; 257]);
        let anim = || chunk(b"ANIM", &[0; 6]);

        assert!(fits(&riff(&[vp8x(0, 16), vp8(16, 16)])));
        assert!(!fits(&riff(&[vp8x(0, 16), vp8(16_383, 16_383)])));
        // Behind another chunk, one of odd length included.
        assert!(!fits(&riff(&[vp8x(0, 16), alpha(), vp8(16_383, 16_383)])));
        // In an animation's first frame, with and without alpha.
        let animated = |frame: Vec<u8>| riff(&[vp8x(ANIMATED, 16), anim(), frame]);
        assert!(fits(&animated(anmf(16, &[vp8(16, 16)]))));
        assert!(!fits(&animated(anmf(16, &[vp8(16_383, 16_383)]))));
        assert!(!fits(&animated(anmf(16, &[alpha(), vp8(16_383, 16_383)]))));
        // The decoder panics on this one: it never compares the two sizes.
        let short = animated(anmf(16, &[alpha(), vp8(32, 32)]));
        assert!(!fits(&short));
        assert!(decode(&short, Bounds::UNTRUSTED).is_none());
        // Cut off anywhere, it is refused, not a panic.
        for end in 0..short.len() {
            assert!(decode(&short[..end], Bounds::UNTRUSTED).is_none());
        }
    }

    #[test]
    fn a_format_not_on_the_list_is_refused() {
        // A 1x1 WBMP, which the codec would decode.
        let wbmp = [0, 0, 1, 1, 0x80, 0, 0, 0];
        assert!(skia_rs_safe::codec::decode_image(&wbmp).is_ok());
        assert!(decode(&wbmp, Bounds::CHOSEN).is_none());
    }

    fn tamed(body: &str) -> Option<SvgDom> {
        let text = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" viewBox="0 0 16 16">{body}</svg>"#
        );
        tame_svg(skia_rs_safe::svg::parse_svg(&text).expect("parses"))
    }

    /// Mutation check: let `Image` through, and the document with the
    /// embedded 8 PB PNG aborts whoever renders it.
    #[test]
    fn an_svg_with_an_image_or_an_outside_reference_is_refused() {
        assert!(tamed(r#"<rect width="16" height="16"/>"#).is_some());
        for body in [
            r#"<image href="data:image/png;base64,iVBORw0KGgo="/>"#,
            r##"<defs><g id="a"><image xlink:href="data:image/png;base64,AAAA"/></g></defs><use href="#a"/>"##,
            r#"<image href="file:///etc/passwd"/>"#,
            r#"<use href="other.svg#a"/>"#,
        ] {
            assert!(tamed(body).is_none(), "{body}");
        }
    }

    #[test]
    fn an_svg_whose_uses_multiply_or_never_end_is_refused() {
        let shape = r#"<g id="a0"><rect width="1" height="1"/></g>"#;
        let level = |n: usize| {
            let uses = format!("<use href=\"#a{}\"/>", n - 1).repeat(10);
            format!("<g id=\"a{n}\">{uses}</g>")
        };
        let nested = |levels: usize| {
            let groups: String = (1..=levels).map(level).collect();
            format!("<defs>{shape}{groups}</defs><use href=\"#a{levels}\"/>")
        };
        assert!(tamed(&nested(2)).is_some(), "a hundred shapes");
        assert!(tamed(&nested(9)).is_none(), "a thousand million");
        assert!(tamed(r##"<g id="a"><use href="#a"/></g>"##).is_none());
        // A clip path is walked again for every element it clips.
        let clip = format!(
            r#"<clipPath id="c">{}</clipPath>"#,
            r#"<rect width="1" height="1"/>"#.repeat(2000)
        );
        let clipped = r#"<rect clip-path="url(#c)" width="1" height="1"/>"#;
        assert!(tamed(&format!("{clip}{}", clipped.repeat(10))).is_some());
        assert!(tamed(&format!("{clip}{}", clipped.repeat(1000))).is_none());
    }

    /// Mutation check: keep `stroke-dasharray` and the render never ends.
    #[test]
    fn dashes_too_short_to_advance_are_drawn_solid() {
        let line = "x2=\"1000000\" stroke=\"#000\"";
        for body in [
            format!(r#"<line {line} stroke-dasharray="0.0001"/>"#),
            format!(r#"<line {line} style="stroke-dasharray:0.0001"/>"#),
            format!(r#"<style>line {{ stroke-dasharray: 0.0001 }}</style><line {line}/>"#),
        ] {
            let dom = tamed(&body).expect("kept");
            let palette = crate::icons::Palette::for_color(crate::css::value::Rgba::TRANSPARENT);
            let image = crate::icons::render::render_dom(&dom, 16, false, &palette);
            assert!(image.is_some(), "{body}");
        }
    }
}
