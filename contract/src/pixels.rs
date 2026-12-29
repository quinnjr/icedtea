//! An image as plain pixels: how one that an app sent as raw data crosses to
//! the shell, and the one place an image is made smaller.

use serde::{Deserialize, Serialize};
use zbus::Type;

/// Rows of 8-bit RGBA, straight (not premultiplied) alpha, with nothing in
/// between. One read off the bus may claim any size: [`Pixels::fit`] checks.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct Pixels {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

impl std::fmt::Debug for Pixels {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Pixels({}x{})", self.width, self.height)
    }
}

/// The notification spec's `(iiibiiay)`: width, height, bytes from one row to
/// the next, whether there is alpha, bits per sample, channels, and the rows.
pub type ImageData<'a> = (i32, i32, i32, bool, i32, i32, &'a [u8]);

impl Pixels {
    /// `None` unless `rgba` holds exactly `width` x `height` pixels, at least
    /// one.
    #[must_use]
    pub fn new(width: u32, height: u32, rgba: Vec<u8>) -> Option<Self> {
        let pixels = Pixels {
            width,
            height,
            rgba,
        };
        pixels.is_whole().then_some(pixels)
    }

    fn is_whole(&self) -> bool {
        let bytes = u64::from(self.width) * u64::from(self.height);
        bytes > 0 && bytes.checked_mul(4) == Some(self.rgba.len() as u64)
    }

    /// The image an app sent, scaled down to `side` ([`Pixels::fit`]). `None`
    /// for one that is not what the spec allows (8 bits a sample; four
    /// channels with alpha, three without), or whose rows are not all there.
    #[must_use]
    pub fn from_image_data(data: ImageData<'_>, side: u32) -> Option<Self> {
        let (width, height, stride, has_alpha, bits, channels, data) = data;
        if bits != 8 || channels != if has_alpha { 4 } else { 3 } {
            return None;
        }
        let (w, h) = (usize::try_from(width).ok()?, usize::try_from(height).ok()?);
        let (stride, c) = (usize::try_from(stride).ok()?, channels as usize);
        let row = w.checked_mul(c)?;
        // The last row may stop short of the stride.
        let whole = stride.checked_mul(h.checked_sub(1)?)?.checked_add(row)?;
        if row == 0 || stride < row || data.len() < whole {
            return None;
        }
        let mut rgba = Vec::with_capacity(w * h * 4);
        for line in data.chunks(stride).take(h) {
            for px in line[..row].chunks_exact(c) {
                rgba.extend_from_slice(&[px[0], px[1], px[2], if has_alpha { px[3] } else { 255 }]);
            }
        }
        Pixels::new(width.unsigned_abs(), height.unsigned_abs(), rgba)?.fit(side)
    }

    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    #[must_use]
    pub fn rgba(&self) -> &[u8] {
        &self.rgba
    }

    /// Scaled down, if need be, until neither side is longer than `side`
    /// (aspect kept, no side less than a pixel), as by [`Pixels::shrunk`].
    /// `None` if it is not whole.
    #[must_use]
    pub fn fit(self, side: u32) -> Option<Self> {
        if !self.is_whole() {
            return None;
        }
        let longest = self.width.max(self.height);
        if longest <= side {
            return Some(self);
        }
        let scaled = |s: u32| {
            let s = (f64::from(s) * f64::from(side) / f64::from(longest)).round();
            (s as u32).clamp(1, side.max(1))
        };
        self.shrunk(scaled(self.width), scaled(self.height))
    }

    /// In `width` x `height`, neither of which may be more than it has. `None`
    /// if one is, or is nothing, or it is not whole.
    ///
    /// Each pixel is the average of the area it stands for, so nothing is
    /// skipped, not even the one-pixel strokes icons are made of, and what is
    /// transparent lends no colour to what is not.
    #[must_use]
    pub fn shrunk(&self, width: u32, height: u32) -> Option<Self> {
        let is_smaller = (1..=self.width).contains(&width) && (1..=self.height).contains(&height);
        if !is_smaller || !self.is_whole() {
            return None;
        }
        let columns = shares(self.width, width);
        let row_bytes = self.width as usize * 4;
        let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
        for (top, rows) in shares(self.height, height) {
            // Colours weighted by their alpha, and the alpha.
            let mut sums = vec![[0.0f32; 4]; width as usize];
            for (line, down) in self.rgba[top * row_bytes..]
                .chunks_exact(row_bytes)
                .zip(rows)
            {
                for (sum, (left, across)) in sums.iter_mut().zip(&columns) {
                    for (px, share) in line[left * 4..].as_chunks::<4>().0.iter().zip(across) {
                        let alpha = f32::from(px[3]) * share * down;
                        for (sum, part) in sum.iter_mut().zip(&px[..3]) {
                            *sum += f32::from(*part) * alpha;
                        }
                        sum[3] += alpha;
                    }
                }
            }
            for [r, g, b, a] in sums {
                let colour = |sum: f32| if a > 0.0 { (sum / a).round() as u8 } else { 0 };
                rgba.extend([colour(r), colour(g), colour(b), a.round() as u8]);
            }
        }
        Pixels::new(width, height, rgba)
    }
}

/// For each of `to` pixels in a line, the stretch of `from` pixels it stands
/// for: where that begins, and each one's share in it (adding up to one).
fn shares(from: u32, to: u32) -> Vec<(usize, Vec<f32>)> {
    let reach = f64::from(from) / f64::from(to);
    (0..to)
        .map(|at| {
            let (start, end) = (f64::from(at) * reach, f64::from(at + 1) * reach);
            let first = start as u32;
            let last = (end.ceil() as u32).min(from);
            let share = |px: u32| {
                let covered = end.min(f64::from(px) + 1.0) - start.max(f64::from(px));
                (covered.max(0.0) / reach) as f32
            };
            (first as usize, (first..last).map(share).collect())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_data_rows_are_repacked_as_rgba() {
        // 2x2 RGB with two bytes of row padding, and none after the last row.
        let data = [1, 2, 3, 4, 5, 6, 0, 0, 7, 8, 9, 10, 11, 12];
        let image = Pixels::from_image_data((2, 2, 8, false, 8, 3, &data), 128).expect("valid");
        assert_eq!(
            image.rgba(),
            [1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255]
        );
        let alpha = Pixels::from_image_data((1, 1, 4, true, 8, 4, &[1, 2, 3, 4]), 128);
        assert_eq!(alpha.expect("rgba").rgba(), [1, 2, 3, 4]);
    }

    /// Mutation check: drop any one condition of `from_image_data`.
    #[test]
    fn inconsistent_image_data_is_refused() {
        let rows = [0u8; 13];
        for (what, data) in [
            ("a row short", (2, 2, 8, false, 8, 3, &rows[..])),
            ("16 bits a sample", (1, 1, 6, false, 16, 3, &rows[..])),
            ("alpha that is not there", (1, 1, 3, true, 8, 3, &rows[..])),
            ("alpha not said", (1, 1, 4, false, 8, 4, &rows[..])),
            ("rows that overlap", (2, 1, 5, false, 8, 3, &rows[..])),
            ("no rows", (1, 0, 3, false, 8, 3, &rows[..])),
            ("no columns", (0, 1, 0, false, 8, 3, &rows[..])),
            ("a negative width", (-1, 1, 3, false, 8, 3, &rows[..])),
            (
                "a size past counting",
                (i32::MAX, i32::MAX, i32::MAX, true, 8, 4, &rows[..]),
            ),
        ] {
            assert_eq!(Pixels::from_image_data(data, 128), None, "{what}");
        }
        assert_eq!(Pixels::new(2, 2, vec![0; 15]), None);
        let lying = Pixels {
            width: u32::MAX,
            height: u32::MAX,
            rgba: vec![0; 4],
        };
        assert_eq!(lying.fit(128), None);
    }

    /// Mutation check: take the first pixel of each stretch alone, or leave
    /// the alpha out of the colours' weights.
    #[test]
    fn a_smaller_image_is_made_of_all_its_pixels() {
        // One white column in four, the rest black.
        let columns = (0..64 * 64).flat_map(|at| match at % 4 {
            0 => [255; 4],
            _ => [0, 0, 0, 255],
        });
        let image = Pixels::new(64, 64, columns.collect()).expect("whole");
        for side in [16, 8] {
            let small = image.clone().fit(side).expect("whole");
            assert_eq!((small.width(), small.height()), (side, side));
            assert!(small.rgba().chunks(4).all(|px| px == [64, 64, 64, 255]));
        }
        // At a size that does not divide it, the light is all there still.
        let small = image.clone().fit(20).expect("whole");
        let light: u32 = small.rgba().chunks(4).map(|px| u32::from(px[0])).sum();
        assert!(light.abs_diff(20 * 20 * 64) < 20 * 20, "{light}");
        assert_eq!(
            image.clone().fit(64),
            Some(image.clone()),
            "one that fits stays"
        );

        assert!(image.shrunk(64, 65).is_none() && image.shrunk(0, 9).is_none());
        let small = image.shrunk(16, 64).expect("whole");
        assert_eq!((small.width(), small.height()), (16, 64));
        assert!(small.rgba().chunks(4).all(|px| px == [64, 64, 64, 255]));

        let edge = (0..16).flat_map(|at| match at % 4 {
            0 => [200, 0, 0, 255],
            _ => [0, 255, 0, 0],
        });
        let small = Pixels::new(4, 4, edge.collect()).and_then(|image| image.fit(2));
        assert_eq!(
            small.expect("whole").rgba()[..8],
            [200, 0, 0, 128, 0, 0, 0, 0]
        );
    }

    #[test]
    fn a_side_never_rounds_to_nothing() {
        let wide = Pixels::new(1500, 10, vec![0x80; 1500 * 10 * 4]).and_then(|i| i.fit(128));
        assert_eq!(wide.map(|i| (i.width(), i.height())), Some((128, 1)));
        let tall = Pixels::new(1, 3000, vec![0x80; 3000 * 4]).and_then(|i| i.fit(128));
        assert_eq!(tall.map(|i| (i.width(), i.height())), Some((1, 128)));
    }
}
