//! How many pixels a surface has for each of its own.
//!
//! Everything is styled, measured and laid out in the logical pixels of a surface, whatever
//! output it is on, so that no line breaks elsewhere on another. Only what is painted knows the
//! scale: a canvas is scaled by it, and whatever has edges is put on whole pixels of the buffer
//! ([`in_pixels`]). At scale 1 the two are the same, and nothing here changes a number.

use std::cell::Cell;

use skia_rs_safe::canvas::{Canvas, ClipOp};
use skia_rs_safe::core::Matrix;
use skia_rs_safe::paint::Paint;

use crate::layout::{Allocation, Rect};

/// An edge this close to the middle of a pixel, in pixels, is in the middle: two boxes that share
/// one have it from different sums.
const NEAR: f32 = 1.0 / 128.0;

/// A scale in 120ths, as `wp_fractional_scale_v1` has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Scale(u32);

impl Default for Scale {
    fn default() -> Self {
        Scale::ONE
    }
}

impl Scale {
    pub const ONE: Scale = Scale(120);

    /// `scale` 120ths. What no output has is taken for the nearest that one could.
    #[must_use]
    pub const fn from_120ths(scale: u32) -> Scale {
        let (least, most) = (Self::ONE.0 / 4, Self::ONE.0 * 8);
        if scale < least {
            Scale(least)
        } else if scale > most {
            Scale(most)
        } else {
            Scale(scale)
        }
    }

    /// `factor` pixels for one.
    #[must_use]
    pub fn whole(factor: i32) -> Scale {
        Scale::from_120ths(u32::try_from(factor).unwrap_or(1).saturating_mul(120))
    }

    #[must_use]
    pub fn as_120ths(self) -> u32 {
        self.0
    }

    #[must_use]
    pub fn is_one(self) -> bool {
        self == Scale::ONE
    }

    #[must_use]
    #[allow(clippy::cast_precision_loss, reason = "at most 960")]
    pub fn factor(self) -> f32 {
        self.0 as f32 / 120.0
    }

    /// The next whole scale: for what is only there in whole ones.
    #[must_use]
    pub fn ceil(self) -> u32 {
        self.0.div_ceil(120)
    }

    /// The whole scale that this is, if it is one.
    #[must_use]
    pub fn as_whole(self) -> Option<u32> {
        self.0.is_multiple_of(120).then_some(self.0 / 120)
    }

    /// The size of the buffer for a surface of `size`, rounded as the protocol says.
    #[must_use]
    pub fn buffer_size(self, size: (u32, u32)) -> (u32, u32) {
        let side = |side: u32| {
            let px = (u64::from(side) * u64::from(self.0) + 60) / 120;
            u32::try_from(px).unwrap_or(u32::MAX).max(1)
        };
        (side(size.0), side(size.1))
    }

    /// How far apart the places are that are the edge of a pixel, if some are at all nearby.
    #[must_use]
    pub fn step(self) -> Option<u32> {
        let (mut a, mut b) = (self.0, Self::ONE.0);
        while b != 0 {
            (a, b) = (b, a % b);
        }
        let step = Self::ONE.0 / a;
        (step <= 8).then_some(step)
    }

    /// `size`, or a little more, so that it is whole pixels. A compositor rounds both edges of a
    /// surface to pixels, and one of another size can come out with one more or less than its
    /// buffer has, by where it is.
    #[must_use]
    pub fn whole_size(self, size: (u32, u32)) -> (u32, u32) {
        let Some(step) = self.step() else {
            return size;
        };
        (size.0.next_multiple_of(step), size.1.next_multiple_of(step))
    }

    /// The edge between two pixels that is nearest to `at`.
    #[must_use]
    pub fn edge(self, at: f32) -> f32 {
        if self.is_one() {
            return at;
        }
        at.mul_add(self.factor(), 0.5 + NEAR).floor()
    }

    /// How many whole pixels something `thick` is: never more than its share, so that a line of
    /// one stays thin, and never none.
    #[must_use]
    pub fn thickness(self, thick: f32) -> f32 {
        if self.is_one() || thick == 0.0 || !thick.is_finite() {
            return thick;
        }
        let px = thick.abs().mul_add(self.factor(), NEAR).floor().max(1.0);
        px.copysign(thick)
    }

    /// `rect`, with its edges on those of pixels. One that is only a line keeps its thickness
    /// wherever it is.
    #[must_use]
    pub fn rect(self, rect: Rect) -> Rect {
        if self.is_one() {
            return rect;
        }
        let side = |at: f32, length: f32| {
            let start = self.edge(at);
            let is_line = length > 0.0 && length <= 1.0;
            let end = if is_line {
                start + self.thickness(length)
            } else {
                self.edge(at + length)
            };
            (start, end - start)
        };
        let ((x, width), (y, height)) = (side(rect.x, rect.width), side(rect.y, rect.height));
        Rect::new(x, y, width, height)
    }

    /// `alloc` in pixels.
    #[must_use]
    pub fn allocation(self, alloc: &Allocation) -> Allocation {
        if self.is_one() {
            return *alloc;
        }
        let (outer, content) = (self.rect(alloc.border_box), self.rect(alloc.content_box));
        let border = alloc.border.map(|width| self.thickness(width));
        let gaps = [
            content.y - outer.y,
            outer.right() - content.right(),
            outer.bottom() - content.bottom(),
            content.x - outer.x,
        ];
        Allocation {
            border_box: outer,
            content_box: content,
            border,
            padding: std::array::from_fn(|side| (gaps[side] - border[side]).max(0.0)),
        }
    }

    /// Curves in pixels.
    #[must_use]
    pub fn radii(self, radii: [[f32; 2]; 4]) -> [[f32; 2]; 4] {
        if self.is_one() {
            return radii;
        }
        radii.map(|corner| corner.map(|radius| radius * self.factor()))
    }

    /// Where a line of text whose baseline is `at` has it, so that the letters stand on the edge
    /// of a pixel. In the coordinates of `at`.
    #[must_use]
    pub fn baseline(self, at: f32) -> f32 {
        if self.is_one() {
            return at;
        }
        self.edge(at) / self.factor()
    }
}

thread_local! {
    static PAINTING: Cell<Scale> = const { Cell::new(Scale::ONE) };
}

/// The scale of the surface that is being painted on this thread. The canvas has it too, but
/// together with what a transform does to it.
#[must_use]
pub fn painting() -> Scale {
    PAINTING.get()
}

/// Do `paint` for a surface of this scale.
pub fn with_painting<T>(scale: Scale, paint: impl FnOnce() -> T) -> T {
    struct Back(Scale);
    impl Drop for Back {
        fn drop(&mut self) {
            PAINTING.set(self.0);
        }
    }
    let _back = Back(PAINTING.replace(scale));
    paint()
}

/// Have `canvas` scaled for the surface that is being painted.
pub fn scale_canvas(canvas: &mut Canvas<'_>) {
    let scale = painting();
    if !scale.is_one() {
        canvas.scale(scale.factor(), scale.factor());
    }
}

/// Do `draw` with `canvas` in pixels of the buffer instead of those of the surface. `draw` is
/// given the scale to convert by.
pub fn in_pixels<T>(canvas: &mut Canvas<'_>, draw: impl FnOnce(&mut Canvas<'_>, Scale) -> T) -> T {
    let scale = painting();
    if scale.is_one() {
        return draw(canvas, scale);
    }
    let was = *canvas.total_matrix();
    let mut matrix: Matrix = was;
    // Divided, not multiplied by the inverse: what was only scaled has to be exactly 1 again.
    for column in [0, 1] {
        for row in 0..3 {
            matrix.values[row * 3 + column] /= scale.factor();
        }
    }
    canvas.set_matrix(&matrix);
    let done = draw(canvas, scale);
    canvas.set_matrix(&was);
    done
}

/// Draw `rect` with its edges on those of pixels.
pub fn draw_rect(canvas: &mut Canvas<'_>, rect: &Rect, paint: &Paint) {
    in_pixels(canvas, |canvas, scale| {
        canvas.draw_rect(&scale.rect(*rect).to_skia(), paint);
    });
}

/// Draw the outline of `rect`, `width` thick, half of it on either side of the edge.
///
/// `paint` has the colour.
pub fn stroke_rect(canvas: &mut Canvas<'_>, rect: &Rect, width: f32, mut paint: Paint) {
    paint.set_style(skia_rs_safe::paint::Style::Stroke);
    in_pixels(canvas, |canvas, scale| {
        let (width, mut rect) = (scale.thickness(width), scale.rect(*rect));
        // Half a pixel on either side of an edge would be a blur of two.
        if !scale.is_one() && width % 2.0 == 1.0 {
            rect = rect.inset([0.5; 4]);
        }
        paint.set_stroke_width(width);
        canvas.draw_rect(&rect.to_skia(), &paint);
    });
}

/// Clip to `rect`, with its edges on those of pixels.
pub fn clip_rect(canvas: &mut Canvas<'_>, rect: &Rect, is_smooth: bool) {
    in_pixels(canvas, |canvas, scale| {
        canvas.clip_rect(&scale.rect(*rect).to_skia(), ClipOp::Intersect, is_smooth);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1.25, 1.5, 1.75 and 2.
    const SCALES: [u32; 4] = [150, 180, 210, 240];

    /// At scale 1 every number stays as it is, also one that is no whole pixel.
    // Mutation checks: leave out the `is_one` of `edge`, `thickness`, `rect` or `allocation`.
    #[test]
    fn nothing_changes_at_scale_one() {
        let one = Scale::ONE;
        assert_eq!(one.edge(0.3), 0.3);
        let rect = Rect::new(0.3, 7.5, 10.4, 0.7);
        assert_eq!(one.rect(rect), rect);
        assert_eq!(one.thickness(0.4).to_bits(), 0.4_f32.to_bits());
        assert_eq!(one.baseline(12.3).to_bits(), 12.3_f32.to_bits());
        let alloc = Allocation {
            border_box: rect,
            content_box: rect.inset([0.1; 4]),
            border: [0.5; 4],
            padding: [0.2; 4],
        };
        assert_eq!(one.allocation(&alloc), alloc);
        assert_eq!(one.buffer_size((1344, 28)), (1344, 28));
    }

    /// Two boxes that share an edge share it on the screen, wherever they are.
    // Mutation check: round the width of a box instead of its other edge.
    #[test]
    fn neighbours_have_neither_a_gap_nor_an_overlap() {
        for scale in SCALES.map(Scale::from_120ths) {
            for step in 0..400_usize {
                #[allow(clippy::cast_precision_loss, reason = "a small number")]
                let x = step as f32 / 4.0;
                let (left, right) = (
                    Rect::new(x, 0.0, 7.0, 3.0),
                    Rect::new(x + 7.0, 0.0, 9.5, 3.0),
                );
                let (left, right) = (scale.rect(left), scale.rect(right));
                assert_eq!(left.right(), right.x, "{scale:?} at {x}");
                assert_eq!(left.x.fract(), 0.0);
            }
        }
    }

    /// What is inside a border begins where the border that is painted ends.
    // Mutation check: leave the borders as they are times the scale.
    #[test]
    fn a_box_has_borders_of_whole_pixels() {
        let border_box = Rect::new(3.0, 5.0, 40.0, 20.0);
        let alloc = Allocation {
            border_box,
            content_box: border_box.inset([3.0; 4]),
            border: [1.0; 4],
            padding: [2.0; 4],
        };
        for (scale, thick) in SCALES.into_iter().zip([1.0, 1.0, 1.0, 2.0]) {
            let scale = Scale::from_120ths(scale);
            let is = scale.allocation(&alloc);
            assert_eq!(is.border, [thick; 4], "{scale:?}");
            let left = is.border_box.x + is.border[3] + is.padding[3];
            assert_eq!(left, is.content_box.x, "{scale:?}");
        }
    }

    /// A line is as thick wherever it is, and one of 1 px is one of the screen's below twice the
    /// scale.
    // Mutation checks: take a thin rectangle by both its edges; round the thickness up.
    #[test]
    fn a_line_has_one_thickness() {
        for (scale, thick) in SCALES.into_iter().zip([1.0, 1.0, 1.0, 2.0]) {
            let scale = Scale::from_120ths(scale);
            for step in 0..50_u8 {
                let line = scale.rect(Rect::new(0.0, f32::from(step), 40.0, 1.0));
                assert_eq!(line.height, thick, "{scale:?} at {step}");
            }
            assert_eq!(scale.thickness(0.2), 1.0, "never none");
            assert_eq!(scale.thickness(-1.0), -thick);
            assert_eq!(scale.thickness(0.0), 0.0);
        }
    }

    /// A size that is whole pixels has as many wherever it is, with both edges rounded.
    // Mutation check: give back the size as it is.
    #[test]
    fn a_whole_size_fits_everywhere() {
        for (scale, step) in SCALES.into_iter().zip([4, 2, 4, 1]) {
            let scale = Scale::from_120ths(scale);
            assert_eq!(scale.step(), Some(step));
            let (width, height) = scale.whole_size((97, 200));
            assert!(
                (97..101).contains(&width) && height == 200,
                "{width} {height}"
            );
            let edge = |at: u32| (f64::from(at) * f64::from(scale.as_120ths()) / 120.0).round();
            for x in 0..50 {
                let pixels = edge(x + width) - edge(x);
                assert_eq!(pixels, f64::from(scale.buffer_size((width, 1)).0), "at {x}");
            }
        }
        assert_eq!(Scale::ONE.whole_size((97, 53)), (97, 53));
        // There is none before 120 of these.
        assert_eq!(Scale::from_120ths(137).whole_size((97, 53)), (97, 53));
    }

    /// As `wp_fractional_scale_v1` has it: rounded half away from zero.
    // Mutation checks: round down; round up.
    #[test]
    fn a_buffer_is_as_large_as_the_protocol_says() {
        let size = |scale, size| Scale::from_120ths(scale).buffer_size(size);
        assert_eq!(size(150, (1344, 28)), (1680, 35));
        assert_eq!(size(150, (2, 1)), (3, 1));
        assert_eq!(size(180, (961, 701)), (1442, 1052));
        assert_eq!(size(60, (1, 1)), (1, 1));
        assert_eq!(size(60, (0, 0)), (1, 1), "none is no buffer");
    }

    /// What is drawn in pixels is not scaled, and what comes after it is again.
    // Mutation checks: leave out setting the matrix back; multiply by 1/scale instead, which
    // leaves a matrix that is not quite 1 at 1.75 or so.
    #[test]
    fn pixels_are_exact_and_only_as_long_as_asked_for() {
        for scale in (30..=960).map(Scale::from_120ths) {
            let mut surface =
                skia_rs_safe::canvas::Surface::new_raster_n32_premul(4, 4).expect("a surface");
            let mut canvas = surface.canvas();
            with_painting(scale, || {
                scale_canvas(&mut canvas);
                let was = *canvas.total_matrix();
                in_pixels(&mut canvas, |canvas, _| {
                    assert_eq!(canvas.total_matrix().values, Matrix::IDENTITY.values);
                });
                assert_eq!(canvas.total_matrix().values, was.values);
            });
            assert_eq!(painting(), Scale::ONE);
        }
    }
}
