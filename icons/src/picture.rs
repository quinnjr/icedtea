//! An icon as it was drawn, before it has the colours of where it is shown.
//!
//! A symbolic icon is drawn once for each size. What is kept of it is not a
//! picture in some colour but how much of each colour a pixel has, so that any
//! palette can be laid on it without the file.

use std::sync::Arc;

use skia_rs_safe::codec::{Image, ImageInfo};
use skia_rs_safe::core::{AlphaType, ColorType};

use crate::theme::Palette;

/// One icon at one size: a square of pixels.
///
/// With its own colours these are 4 bytes each, premultiplied RGBA. Of a
/// symbolic one they are 8: how much of the palette's four colours there is in
/// the pixel, and then the pixel as it is when all four are black.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Picture {
    side: i32,
    symbolic: bool,
    pixels: Arc<[u8]>,
}

impl Picture {
    /// `None` if `pixels` are not as many as `side` says.
    pub(crate) fn new(side: i32, symbolic: bool, pixels: impl Into<Arc<[u8]>>) -> Option<Picture> {
        let pixels = pixels.into();
        (pixels.len() == Self::len(side, symbolic)).then_some(Picture {
            side,
            symbolic,
            pixels,
        })
    }

    /// How many bytes such a picture is.
    pub(crate) fn len(side: i32, symbolic: bool) -> usize {
        usize::try_from(side).unwrap_or(0).pow(2) * if symbolic { 8 } else { 4 }
    }

    /// The one that these three drawings of a symbolic icon make: with all
    /// colours black, with the first three red, green and blue, and with only
    /// the last red.
    pub(crate) fn from_drawings(
        side: i32,
        black: &[u8],
        three: &[u8],
        last: &[u8],
    ) -> Option<Picture> {
        let drawings = black.as_chunks::<4>().0.iter();
        let drawings = drawings
            .zip(three.as_chunks::<4>().0)
            .zip(last.as_chunks::<4>().0);
        let mut pixels = Vec::with_capacity(Self::len(side, true));
        for ((black, three), last) in drawings {
            for channel in 0..3 {
                pixels.push(three[channel].saturating_sub(black[channel]));
            }
            pixels.push(last[0].saturating_sub(black[0]));
            pixels.extend(black);
        }
        Picture::new(side, true, pixels)
    }

    /// How many pixels it is a side.
    #[must_use]
    pub fn side(&self) -> i32 {
        self.side
    }

    /// Whether it takes its colours from the palette.
    #[must_use]
    pub fn is_symbolic(&self) -> bool {
        self.symbolic
    }

    /// Whether there is nothing to see in it, in any colours.
    #[must_use]
    pub fn is_blank(&self) -> bool {
        let pixel = if self.symbolic { 8 } else { 4 };
        self.pixels.chunks_exact(pixel).all(|px| px[pixel - 1] == 0)
    }

    pub(crate) fn bytes(&self) -> &Arc<[u8]> {
        &self.pixels
    }

    /// Its pixels in the colours of `palette`, if it is symbolic: tightly packed
    /// premultiplied RGBA.
    #[must_use]
    pub fn coloured(&self, palette: &Palette) -> Arc<[u8]> {
        if !self.symbolic {
            return Arc::clone(&self.pixels);
        }
        let colours = palette.key().map(|argb| {
            let [alpha, rgb @ ..] = argb.to_be_bytes().map(u32::from);
            (rgb.map(|channel| channel * alpha), 255 - alpha)
        });
        let mut out = Vec::with_capacity(self.pixels.len() / 2);
        for pixel in self.pixels.as_chunks::<8>().0 {
            let (shares, own) = pixel.split_at(4);
            let shares = || shares.iter().map(|share| u32::from(*share)).zip(&colours);
            let clear: u32 = shares().map(|(share, (_, clear))| share * clear).sum();
            let alpha = u32::from(own[3]).saturating_sub((clear + 127) / 255);
            for channel in 0..3 {
                let sum: u32 = shares().map(|(share, (rgb, _))| share * rgb[channel]).sum();
                let value = u32::from(own[channel]) + (sum + 32_512) / 65_025;
                out.push(value.min(alpha) as u8);
            }
            out.push(alpha as u8);
        }
        out.into()
    }

    /// [`coloured`](Self::coloured), to draw with skia.
    #[must_use]
    pub fn image(&self, palette: &Palette) -> Option<Image> {
        let info = ImageInfo::new(self.side, self.side, ColorType::Rgba8888, AlphaType::Premul);
        let row = usize::try_from(self.side).ok()? * 4;
        Image::from_raster_data(&info, &self.coloured(palette), row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Rgba;

    /// Every colour of the palette goes where it belongs, and what is no colour
    /// of the palette's stays as it is.
    // Mutation check: leave out a share, or the pixel's own colour, or an
    // alpha.
    #[test]
    fn a_palette_is_laid_on_each_pixel() {
        let colour = |r: u8, g: u8, b: u8, a: u8| Rgba {
            r: f32::from(r) / 255.0,
            g: f32::from(g) / 255.0,
            b: f32::from(b) / 255.0,
            a: f32::from(a) / 255.0,
        };
        let palette = Palette {
            foreground: colour(10, 20, 30, 255),
            success: colour(40, 50, 60, 255),
            warning: colour(70, 80, 90, 51),
            error: colour(100, 110, 120, 255),
        };
        // Of each colour in turn all there is; half of the first and of the
        // last; and one that has a colour of its own.
        let pixels: [([u8; 8], [u8; 4]); 7] = [
            ([255, 0, 0, 0, 0, 0, 0, 255], [10, 20, 30, 255]),
            ([0, 255, 0, 0, 0, 0, 0, 255], [40, 50, 60, 255]),
            ([0, 0, 255, 0, 0, 0, 0, 255], [14, 16, 18, 51]),
            ([0, 0, 0, 255, 0, 0, 0, 255], [100, 110, 120, 255]),
            ([51, 0, 0, 51, 0, 0, 0, 102], [22, 26, 30, 102]),
            ([0, 0, 0, 0, 200, 5, 7, 255], [200, 5, 7, 255]),
            ([0, 0, 0, 0, 0, 0, 0, 0], [0, 0, 0, 0]),
        ];
        for (pixel, want) in pixels {
            let picture = Picture::new(1, true, pixel).expect("one pixel");
            assert_eq!(*picture.coloured(&palette), want, "{pixel:?}");
        }
        assert_eq!(Picture::new(1, false, [0; 8]), None);
    }
}
