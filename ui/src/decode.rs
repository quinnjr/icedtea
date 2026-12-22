//! Every image file this crate decodes, but for SVG, goes through [`decode`].
//!
//! It decodes in the calling process, where a file can cost whatever its
//! decoder makes of it. The sizes a file declares are checked first, its own
//! and those of the images it is a container for, which covers a damaged or an
//! overly large one. It does not cover one made to do
//! harm: a file that another program names is decoded in a process of its own,
//! with limits set by the kernel (the shell's `notif_icons`).

use skia_rs_safe::codec::{Image, ImageFormat, ImageInfo, decode_image, get_image_dimensions};
use skia_rs_safe::core::{AlphaType, ColorType};

use crate::icons::MAX_ICON_PX;

/// The largest image a caller will have decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Bounds {
    side: u32,
    pixels: u64,
}

impl Bounds {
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
    fn fit(self, width: u32, height: u32) -> bool {
        width > 0
            && height > 0
            && width <= self.side
            && height <= self.side
            && u64::from(width) * u64::from(height) <= self.pixels
    }

    /// Whether every image in the container `bytes` is within these bounds.
    ///
    /// They are not looked up where the container says they are: whatever its
    /// decoder could take for one starts with `start` and has the size that
    /// `size_of` reads there, so wherever that is found counts.
    fn fit_all_inside(
        self,
        bytes: &[u8],
        start: &[u8],
        size_of: fn(&[u8]) -> Option<(u32, u32)>,
    ) -> bool {
        (0..bytes.len())
            .map(|at| &bytes[at..])
            .filter(|rest| rest.starts_with(start))
            .filter_map(size_of)
            .all(|(width, height)| self.fit(width, height))
    }
}

/// Decode an image file (PNG, JPEG, GIF, WebP, BMP or ICO; an animation's
/// first frame). `None` for any other format, a damaged file, or one that
/// declares an image past `bounds`.
pub(crate) fn decode(bytes: &[u8], bounds: Bounds) -> Option<Image> {
    // The codec would need the C libwebp for it.
    if ImageFormat::from_magic(bytes) == ImageFormat::WebP {
        return decode_webp(bytes, bounds);
    }
    if !codec_may_decode(bytes, bounds) {
        return None;
    }
    decode_image(bytes).ok()
}

/// Whether the codec's own `decode_image` can be let loose on `bytes`: a
/// format on [`decode`]'s list (but for WebP) that declares nothing past
/// `bounds`.
///
/// A PNG, JPEG or BMP has one size, the one its decoder goes by. A GIF's
/// first frame can be larger than the GIF, up to a limit of the decoder's own
/// (50 MB). An ICO's directory says nothing binding about the images in it.
pub(crate) fn codec_may_decode(bytes: &[u8], bounds: Bounds) -> bool {
    let size = || match ImageFormat::from_magic(bytes) {
        // The codec does not read a GIF's size without decoding it.
        ImageFormat::Gif => Some((le16(bytes.get(6..)?)?, le16(bytes.get(8..)?)?)),
        ImageFormat::Ico if !bounds.fit_all_inside(bytes, PNG_START, png_size) => None,
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Bmp | ImageFormat::Ico => {
            let (width, height) = get_image_dimensions(bytes).ok()?;
            Some((u32::try_from(width).ok()?, u32::try_from(height).ok()?))
        }
        _ => None,
    };
    size().is_some_and(|(width, height)| bounds.fit(width, height))
}

fn le16(bytes: &[u8]) -> Option<u32> {
    bytes.first_chunk().map(|b| u16::from_le_bytes(*b).into())
}

/// What a PNG starts with, in a file or in a container.
const PNG_START: &[u8] = b"\x89PNG\r\n\x1a\n";

/// The size of the PNG that `bytes` start with. Its first chunk has it, or its
/// decoder refuses the file.
fn png_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let side = |at| Some(u32::from_be_bytes(*bytes.get(at..)?.first_chunk()?));
    Some((side(16)?, side(20)?))
}

/// The size of the lossy bitstream in the WebP chunk that `bytes` start with:
/// `VP8 `, the chunk's length, a tag of three bytes, three that never differ,
/// and then the size.
fn vp8_size(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.get(11..14)? != [0x9d, 0x01, 0x2a] {
        return None;
    }
    let side = |at| Some(le16(bytes.get(at..)?)? & 0x3fff);
    Some((side(14)?, side(16)?))
}

/// A WebP file, its first frame for an animation.
fn decode_webp(bytes: &[u8], bounds: Bounds) -> Option<Image> {
    let mut decoder = image_webp::WebPDecoder::new(std::io::Cursor::new(bytes)).ok()?;
    let (width, height) = decoder.dimensions();
    // The decoder makes room for a lossy frame before it compares its size to
    // the one the file declares. (With a lossless one it is the other way
    // round.)
    if !bounds.fit(width, height) || !bounds.fit_all_inside(bytes, b"VP8 ", vp8_size) {
        return None;
    }
    let mut buf = vec![0u8; decoder.output_buffer_size()?];
    // It indexes out of range for a frame that is not the size it says it is.
    let read = std::panic::AssertUnwindSafe(|| decoder.read_image(&mut buf));
    std::panic::catch_unwind(read).ok()?.ok()?;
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Files that declare 65,535 pixels a side, or as near as the format
    /// comes, and hold none.
    ///
    /// Mutation check: have `fit` return `true`, and the first of them takes
    /// 16 GiB.
    #[test]
    fn a_file_that_declares_too_large_an_image_is_refused() {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend([0, 0, 0xff, 0xff, 0, 0, 0xff, 0xff, 8, 6, 0, 0, 0]);
        let jpeg = b"\xff\xd8\xff\xc0\0\x0b\x08\xff\xff\xff\xff\x01\x01\x11\0".to_vec();
        let gif = b"GIF89a\xff\xff\xff\xff\0\0\0".to_vec();
        let mut bmp = b"BM".to_vec();
        bmp.resize(54, 0);
        bmp[14] = 40;
        bmp[18..22].copy_from_slice(&65_535i32.to_le_bytes());
        bmp[22..26].copy_from_slice(&(-65_535i32).to_le_bytes());
        for bytes in [png, jpeg, gif, bmp] {
            let format = ImageFormat::from_magic(&bytes);
            assert_ne!(format, ImageFormat::Unknown);
            assert!(decode(&bytes, Bounds::CHOSEN).is_none(), "{format:?}");
        }
        assert!(!Bounds::CHOSEN.fit(65_535, 65_535));
        // A 24 MP photo, an 8K wallpaper, a 108 MP phone photo.
        for (w, h) in [(6000, 4000), (7680, 4320), (12_000, 9000)] {
            assert!(Bounds::CHOSEN.fit(w, h), "{w}x{h}");
        }
    }

    /// One of 16x16 by its directory, with a PNG of `side` pixels a side in it.
    fn ico(side: u32) -> Vec<u8> {
        let mut png = PNG_START.to_vec();
        png.extend(b"\0\0\0\rIHDR");
        png.extend(side.to_be_bytes());
        png.extend(side.to_be_bytes());
        png.extend([8, 6, 0, 0, 0, 0, 0, 0, 0]);
        let mut ico = vec![0, 0, 1, 0, 1, 0, 16, 16, 0, 0, 1, 0, 32, 0];
        ico.extend((png.len() as u32).to_le_bytes());
        ico.extend(22u32.to_le_bytes());
        ico.extend(png);
        ico
    }

    /// A container says one size, and what is in it another.
    ///
    /// Mutation check: in `codec_may_decode` or `decode_webp`, drop
    /// `fit_all_inside`.
    #[test]
    fn an_image_in_a_container_has_the_same_bounds() {
        let few = Bounds {
            side: 64,
            pixels: 64 * 64,
        };
        let get = |ico: &[u8]| get_image_dimensions(ico).expect("a directory");
        assert_eq!(get(&ico(60_000)), (16, 16));
        assert!(codec_may_decode(&ico(64), few));
        assert!(!codec_may_decode(&ico(65), few));
        assert!(decode(&ico(60_000), Bounds::CHOSEN).is_none());
        // (That the decoder does not come to it shows in that it is refused as
        // too large, not in what is allocated.)
        let fits = |side| few.fit_all_inside(&webp(side), b"VP8 ", vp8_size);
        assert!(fits(64) && !fits(65) && !fits(16_383));
        let decoder = image_webp::WebPDecoder::new(std::io::Cursor::new(webp(65)));
        assert_eq!(decoder.expect("a header").dimensions(), (16, 16));
    }

    /// Mutation check: drop the `catch_unwind`.
    #[test]
    fn a_webp_its_decoder_panics_on_is_only_refused() {
        assert!(decode(&webp(32), Bounds::CHOSEN).is_none());
    }

    /// An animated WebP whose frame, 16x16, holds a bitstream of `side` pixels
    /// a side and has an alpha chunk: `image-webp` panics on it if that is
    /// more.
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

    #[test]
    fn a_format_not_on_the_list_is_refused() {
        // A 1x1 WBMP, which the codec would decode.
        let wbmp = [0, 0, 1, 1, 0x80, 0, 0, 0];
        assert!(decode_image(&wbmp).is_ok());
        assert!(decode(&wbmp, Bounds::CHOSEN).is_none());
    }
}
