//! Rounded-rectangle path construction.
//!
//! `skia-rs-safe` 0.4.0 has an `RRect` value type but nothing that draws or
//! clips one: there is no `draw_rrect`, no `draw_drrect` and no
//! `clip_rrect`, and `PathBuilder::add_round_rect` takes a single uniform
//! `(rx, ry)`. CSS needs four independent elliptical corners, so every
//! rounded shape in this crate is built here, out of straight segments and
//! SVG-form elliptical arcs.

use skia_rs_safe::canvas::{Canvas, ClipOp, Surface};
use skia_rs_safe::core::Color;
use skia_rs_safe::paint::BlendMode;
use skia_rs_safe::path::{FillType, Path, PathBuilder};

use crate::layout::Rect;

/// One edge of a box, for per-side border painting.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Side {
    /// The top edge.
    Top,
    /// The right edge.
    Right,
    /// The bottom edge.
    Bottom,
    /// The left edge.
    Left,
}

/// Replace a non-finite or negative number with zero.
fn sane(v: f32) -> f32 {
    if v.is_finite() && v > 0.0 { v } else { 0.0 }
}

/// Scale `radii` down so that no pair of corner radii overflows its edge.
///
/// CSS Backgrounds and Borders L3 §5.5: compute `f` as the minimum over the
/// four edges of `edge_length / (radius_a + radius_b)`, and if `f < 1`
/// multiply *every* radius by `f`. Scaling each corner independently would
/// change the shape's proportions, which CSS explicitly forbids.
#[must_use]
pub fn clamp_radii(rect: Rect, radii: [[f32; 2]; 4]) -> [[f32; 2]; 4] {
    let w = sane(rect.width);
    let h = sane(rect.height);
    let r = [
        [sane(radii[0][0]), sane(radii[0][1])],
        [sane(radii[1][0]), sane(radii[1][1])],
        [sane(radii[2][0]), sane(radii[2][1])],
        [sane(radii[3][0]), sane(radii[3][1])],
    ];

    let ratio = |edge: f32, a: f32, b: f32| -> f32 {
        let sum = a + b;
        if sum > 0.0 { edge / sum } else { f32::INFINITY }
    };
    let f = ratio(w, r[0][0], r[1][0])
        .min(ratio(w, r[3][0], r[2][0]))
        .min(ratio(h, r[0][1], r[3][1]))
        .min(ratio(h, r[1][1], r[2][1]));

    if f >= 1.0 || !f.is_finite() {
        return r;
    }
    [
        [r[0][0] * f, r[0][1] * f],
        [r[1][0] * f, r[1][1] * f],
        [r[2][0] * f, r[2][1] * f],
        [r[3][0] * f, r[3][1] * f],
    ]
}

/// Shrink `radii` by the adjacent side widths (top, right, bottom, left).
///
/// Each corner loses the width of the side it touches on that axis: the
/// top-left x-radius loses the left width, its y-radius the top width.
#[must_use]
pub fn inner_radii(radii: &[[f32; 2]; 4], sides: [f32; 4]) -> [[f32; 2]; 4] {
    let [top, right, bottom, left] = [
        sane(sides[0]),
        sane(sides[1]),
        sane(sides[2]),
        sane(sides[3]),
    ];
    let shrink =
        |r: [f32; 2], dx: f32, dy: f32| [(sane(r[0]) - dx).max(0.0), (sane(r[1]) - dy).max(0.0)];
    [
        shrink(radii[0], left, top),
        shrink(radii[1], right, top),
        shrink(radii[2], right, bottom),
        shrink(radii[3], left, bottom),
    ]
}

/// Clip `canvas` to `rect` with rounded corners, or to all but that.
///
/// The rasterizer finds a path's coverage by testing sixteen points in every
/// pixel of the surface against it, which for a window-sized box takes longer
/// than all of the rest of its painting. Most boxes that size are square, and
/// a rectangle's coverage is simple arithmetic.
pub fn clip_rounded(canvas: &mut Canvas<'_>, rect: Rect, radii: &[[f32; 2]; 4], op: ClipOp) {
    let square = radii
        .iter()
        .all(|[x, y]| sane(*x) == 0.0 || sane(*y) == 0.0);
    let finite = [rect.x, rect.y, rect.width, rect.height]
        .iter()
        .all(|v| v.is_finite());
    if square && finite {
        let (right, bottom) = (rect.x + sane(rect.width), rect.y + sane(rect.height));
        canvas.clip_rect(
            &skia_rs_safe::core::Rect::new(rect.x, rect.y, right, bottom),
            op,
            true,
        );
    } else {
        clip_to_path(canvas, &rounded_rect_path(rect, radii), op);
    }
}

/// Clip `canvas` to `shape`, at the price [`clip_rounded`] avoids.
fn clip_to_path(canvas: &mut Canvas<'_>, shape: &Path, op: ClipOp) {
    #[cfg(test)]
    SURFACE_CLIPS.with(|n| n.set(n.get() + 1));
    canvas.clip_path(shape, op, true);
}

#[cfg(test)]
thread_local! {
    /// How many clips tested every pixel of the surface: see [`clip_rounded`].
    pub(crate) static SURFACE_CLIPS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Whether `canvas` draws one of our pixels on exactly one of its own, so that
/// an offscreen of the same size can be drawn back without resampling it.
pub(crate) fn is_pixel_aligned(canvas: &Canvas<'_>) -> bool {
    let m = canvas.total_matrix();
    let unit = |v: f32| (v - 1.0).abs() < f32::EPSILON;
    let whole = |v: f32| v.is_finite() && v.fract() == 0.0;
    m.skew_x() == 0.0
        && m.skew_y() == 0.0
        && unit(m.scale_x())
        && unit(m.scale_y())
        && whole(m.translation().x)
        && whole(m.translation().y)
}

/// What is cut away for only the inside of `shape` to be left in `area`.
fn all_but(area: Rect, shape: &Path) -> Path {
    let mut b = PathBuilder::with_fill_type(FillType::EvenOdd);
    b.add_path(&rounded_rect_path(area, &[[0.0; 2]; 4]));
    b.add_path(shape);
    let mut path = b.build();
    path.set_fill_type(FillType::EvenOdd);
    path
}

/// Erase what `canvas` holds inside `rect` with rounded corners, or, for
/// [`ClipOp::Intersect`], everything within `area` that is outside it.
///
/// What is left is what clipping to it would have let through.
pub(crate) fn cut_rounded(
    canvas: &mut Canvas<'_>,
    rect: Rect,
    radii: &[[f32; 2]; 4],
    op: ClipOp,
    area: Rect,
) {
    cut_path(canvas, &rounded_rect_path(rect, radii), op, area);
}

fn cut_path(canvas: &mut Canvas<'_>, shape: &Path, op: ClipOp, area: Rect) {
    let mut paint = crate::paint::fill_paint(crate::css::value::Rgba {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 1.0,
    });
    paint.set_blend_mode(BlendMode::DstOut);
    match op {
        ClipOp::Difference => canvas.draw_path(shape, &paint),
        ClipOp::Intersect => canvas.draw_path(&all_but(area, shape), &paint),
    }
}

/// Run `draw`, which stays within `area`, clipped as [`clip_rounded`] would.
///
/// See [`draw_trimmed`].
pub(crate) fn draw_clipped(
    canvas: &mut Canvas<'_>,
    rect: Rect,
    radii: &[[f32; 2]; 4],
    op: ClipOp,
    area: Rect,
    draw: impl FnOnce(&mut Canvas<'_>),
) {
    let shape = rounded_rect_path(rect, radii);
    let clip = |canvas: &mut Canvas<'_>| clip_rounded(canvas, rect, radii, op);
    draw_trimmed(canvas, &shape, op, area, clip, draw);
}

/// Run `draw`, which stays within `area`, clipped to `shape`.
///
/// See [`draw_trimmed`].
pub(crate) fn draw_clipped_to_path(
    canvas: &mut Canvas<'_>,
    shape: &Path,
    area: Rect,
    draw: impl FnOnce(&mut Canvas<'_>),
) {
    let op = ClipOp::Intersect;
    let clip = |canvas: &mut Canvas<'_>| clip_to_path(canvas, shape, op);
    draw_trimmed(canvas, shape, op, area, clip, draw);
}

/// Run `draw`, which stays within `area`, clipped to `shape`, or to all but
/// that.
///
/// At the cost of the box rather than of the surface: the drawing goes to an
/// offscreen no larger than what of `area` is visible, which is then trimmed.
/// Only for drawing that blends as `SrcOver`, which is what makes drawing it
/// apart the same thing. Where an offscreen would not line up with the
/// canvas's pixels, `clip` is what does it.
fn draw_trimmed(
    canvas: &mut Canvas<'_>,
    shape: &Path,
    op: ClipOp,
    area: Rect,
    clip: impl FnOnce(&mut Canvas<'_>),
    draw: impl FnOnce(&mut Canvas<'_>),
) {
    let Some(visible) = crate::paint::background::drawable_bounds(canvas)
        .and_then(|bounds| crate::paint::background::intersect(area, bounds))
    else {
        return;
    };
    let (x, y) = (visible.x.floor(), visible.y.floor());
    let (w, h) = (visible.right().ceil() - x, visible.bottom().ceil() - y);
    #[allow(
        clippy::cast_possible_truncation,
        reason = "no larger than the surface: `visible` was intersected with it"
    )]
    let offscreen = is_pixel_aligned(canvas)
        .then(|| Surface::new_raster_n32_premul(w as i32, h as i32))
        .flatten();
    let Some(mut offscreen) = offscreen else {
        let save = canvas.save();
        clip(canvas);
        draw(canvas);
        canvas.restore_to_count(save);
        return;
    };
    {
        let mut inner = offscreen.canvas();
        inner.clear(Color::TRANSPARENT);
        inner.translate(-x, -y);
        draw(&mut inner);
        // A pixel more, so that no edge of it is on the offscreen's own.
        let area = Rect::new(x, y, w, h).outset([1.0; 4]);
        cut_path(&mut inner, shape, op, area);
    }
    if let Some(image) = offscreen.make_image_snapshot() {
        canvas.draw_image(&image, x, y, None);
    }
}

/// A closed path around `rect` with per-corner elliptical radii.
///
/// `radii` is `[TopLeft, TopRight, BottomRight, BottomLeft]`, each
/// `[rx, ry]`; the radii are clamped to the rect before use, so a caller may
/// pass raw computed values.
#[must_use]
pub fn rounded_rect_path(rect: Rect, radii: &[[f32; 2]; 4]) -> Path {
    let r = clamp_radii(rect, *radii);
    let x = if rect.x.is_finite() { rect.x } else { 0.0 };
    let y = if rect.y.is_finite() { rect.y } else { 0.0 };
    let w = sane(rect.width);
    let h = sane(rect.height);
    let (right, bottom) = (x + w, y + h);

    let mut b = PathBuilder::new();
    b.move_to(x + r[0][0], y);
    b.line_to(right - r[1][0], y);
    if r[1][0] > 0.0 && r[1][1] > 0.0 {
        b.arc_to(r[1][0], r[1][1], 0.0, false, true, right, y + r[1][1]);
    } else {
        b.line_to(right, y);
    }
    b.line_to(right, bottom - r[2][1]);
    if r[2][0] > 0.0 && r[2][1] > 0.0 {
        b.arc_to(r[2][0], r[2][1], 0.0, false, true, right - r[2][0], bottom);
    } else {
        b.line_to(right, bottom);
    }
    b.line_to(x + r[3][0], bottom);
    if r[3][0] > 0.0 && r[3][1] > 0.0 {
        b.arc_to(r[3][0], r[3][1], 0.0, false, true, x, bottom - r[3][1]);
    } else {
        b.line_to(x, bottom);
    }
    b.line_to(x, y + r[0][1]);
    if r[0][0] > 0.0 && r[0][1] > 0.0 {
        b.arc_to(r[0][0], r[0][1], 0.0, false, true, x + r[0][0], y);
    } else {
        b.line_to(x, y);
    }
    b.close();
    b.build()
}

/// The ring between two rounded rects, as one even-odd path.
///
/// There is no `draw_drrect` in `skia-rs`, so the two contours share a path
/// and the even-odd rule punches the hole.
#[must_use]
pub fn rounded_ring_path(
    outer: Rect,
    outer_radii: &[[f32; 2]; 4],
    inner: Rect,
    inner_radii: &[[f32; 2]; 4],
) -> Path {
    let mut b = PathBuilder::with_fill_type(FillType::EvenOdd);
    b.add_path(&rounded_rect_path(outer, outer_radii));
    b.add_path(&rounded_rect_path(inner, inner_radii));
    let mut path = b.build();
    path.set_fill_type(FillType::EvenOdd);
    path
}

/// One side's share of a border ring: the ring is `sides` wide (top, right,
/// bottom, left) and has the outer corners `radii`.
///
/// Intersecting the ring with this quadrilateral is how each side gets its own
/// width and colour while still meeting its neighbours on the diagonal,
/// exactly as GTK draws a mixed border. Stroking cannot express that.
///
/// A square corner is divided from the outer corner to the inner one. The band
/// of a rounded one bends around the inner corner, so there the line goes on,
/// until it has left the box the corner's curves are in.
#[must_use]
pub fn side_wedge(
    outer: Rect,
    sides: [f32; 4],
    radii: &[[f32; 2]; 4],
    side: Side,
) -> [(f32, f32); 4] {
    let ox = if outer.x.is_finite() { outer.x } else { 0.0 };
    let oy = if outer.y.is_finite() { outer.y } else { 0.0 };
    let (or, ob) = (ox + sane(outer.width), oy + sane(outer.height));
    let [top, right, bottom, left] = sides.map(sane);
    let r = clamp_radii(outer, *radii);
    // How far in the dividing line of a corner ends.
    let reach = |dx: f32, dy: f32, [rx, ry]: [f32; 2]| {
        let steps = |radius: f32, step: f32| {
            if step > 0.0 {
                radius / step
            } else {
                f32::INFINITY
            }
        };
        let t = steps(rx, dx).min(steps(ry, dy));
        let t = if t.is_finite() { t.max(1.0) } else { 1.0 };
        (dx * t, dy * t)
    };
    let tl = reach(left, top, r[0]);
    let tr = reach(right, top, r[1]);
    let br = reach(right, bottom, r[2]);
    let bl = reach(left, bottom, r[3]);
    let (tl, tr) = ((ox + tl.0, oy + tl.1), (or - tr.0, oy + tr.1));
    let (br, bl) = ((or - br.0, ob - br.1), (ox + bl.0, ob - bl.1));
    match side {
        Side::Top => [(ox, oy), (or, oy), tr, tl],
        Side::Right => [(or, oy), (or, ob), br, tr],
        Side::Bottom => [(or, ob), (ox, ob), bl, br],
        Side::Left => [(ox, ob), (ox, oy), tl, bl],
    }
}

/// The closed path through `points`, and the box it fills.
pub(crate) fn polygon(points: &[(f32, f32)]) -> (Path, Rect) {
    let mut b = PathBuilder::new();
    let (mut lo, mut hi) = ((f32::MAX, f32::MAX), (f32::MIN, f32::MIN));
    for (index, &(x, y)) in points.iter().enumerate() {
        if index == 0 {
            b.move_to(x, y);
        } else {
            b.line_to(x, y);
        }
        lo = (lo.0.min(x), lo.1.min(y));
        hi = (hi.0.max(x), hi.1.max(y));
    }
    b.close();
    let bounds = Rect::new(lo.0, lo.1, hi.0 - lo.0, hi.1 - lo.1);
    (b.build(), bounds)
}

#[cfg(test)]
mod tests {
    use super::{
        Side, clamp_radii, clip_rounded, inner_radii, polygon, rounded_rect_path,
        rounded_ring_path, side_wedge,
    };
    use crate::layout::Rect;
    use skia_rs_safe::core::Point;
    use skia_rs_safe::path::FillType;

    const SQUARE: [[f32; 2]; 4] = [[0.0, 0.0]; 4];

    /// Trimming a drawing to a shape leaves what clipping it to that would.
    // Mutation check: skip the cut in `draw_trimmed`, or cut for the
    // other operation.
    #[test]
    fn a_trimmed_drawing_covers_what_a_clipped_one_does() {
        use skia_rs_safe::canvas::{Canvas, ClipOp, Surface};
        let paint = crate::paint::fill_paint(crate::css::value::Rgba {
            r: 1.0,
            g: 0.5,
            b: 0.0,
            a: 0.75,
        });
        let area = Rect::new(2.25, 3.0, 30.0, 24.5);
        let round = [[6.0, 6.0], [2.0, 5.0], [0.0, 0.0], [9.0, 9.0]];
        for rect in [
            Rect::new(5.0, 6.0, 20.0, 15.0),
            Rect::new(5.5, 6.25, 20.0, 15.5),
        ] {
            for op in [ClipOp::Intersect, ClipOp::Difference] {
                let painted = |run: &dyn Fn(&mut Canvas<'_>)| {
                    let mut surface = Surface::new_raster_n32_premul(40, 32).expect("surface");
                    let mut canvas = surface.canvas();
                    canvas.clear(skia_rs_safe::core::Color::WHITE);
                    canvas.translate(1.0, -2.0);
                    run(&mut canvas);
                    drop(canvas);
                    surface.pixels().to_vec()
                };
                let field = rounded_rect_path(area, &SQUARE);
                let trimmed = painted(&|canvas| {
                    super::draw_clipped(canvas, rect, &round, op, area, |canvas| {
                        canvas.draw_path(&field, &paint);
                    });
                });
                let clipped = painted(&|canvas| {
                    super::clip_rounded(canvas, rect, &round, op);
                    canvas.draw_path(&field, &paint);
                });
                // The two sample a curve's edge at different points.
                let worst = trimmed
                    .iter()
                    .zip(&clipped)
                    .map(|(a, b)| a.abs_diff(*b))
                    .max();
                assert!(worst <= Some(24), "{op:?} {rect:?}: off by {worst:?}");
            }
        }
    }

    /// Under a transform an offscreen would be resampled, so the canvas is
    /// clipped; a square box still at the price of a rectangle.
    // Mutation check: have `draw_clipped` clip to its path.
    #[test]
    fn a_square_box_off_the_pixel_grid_is_clipped_as_a_rectangle() {
        use skia_rs_safe::canvas::{ClipOp, Surface};
        let rect = Rect::new(3.0, 4.0, 10.0, 8.0);
        let mut surface = Surface::new_raster_n32_premul(20, 20).expect("surface");
        let mut canvas = surface.canvas();
        canvas.scale(0.8, 0.8);
        for (radii, clips) in [(SQUARE, 0), ([[3.0, 3.0]; 4], 1)] {
            let before = super::SURFACE_CLIPS.get();
            let mut drawn = false;
            super::draw_clipped(&mut canvas, rect, &radii, ClipOp::Intersect, rect, |_| {
                drawn = true;
            });
            assert!(drawn);
            assert_eq!(super::SURFACE_CLIPS.get() - before, clips, "{radii:?}");
        }
    }

    /// Clipping to a square box as a rectangle covers what its path does.
    // Mutation check: always clip to the path, and the first half fails; clip
    // a rounded box to its rectangle, and the second does.
    #[test]
    fn a_square_box_is_clipped_as_the_rectangle_it_is() {
        use skia_rs_safe::canvas::{Canvas, ClipOp, DrawCommand, Surface};
        let rect = Rect::new(3.0, 4.0, 10.0, 8.0);
        let round = [[0.0, 0.0], [3.0, 3.0], [0.0, 0.0], [0.0, 0.0]];
        let paint = crate::paint::fill_paint(crate::css::value::Rgba {
            r: 1.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        });
        let everything = rounded_rect_path(Rect::new(0.0, 0.0, 20.0, 20.0), &SQUARE);
        for op in [ClipOp::Intersect, ClipOp::Difference] {
            for (radii, as_rect) in [(SQUARE, true), (round, false)] {
                let mut commands = Vec::new();
                clip_rounded(
                    &mut Canvas::new_recording(&mut commands, 20, 20),
                    rect,
                    &radii,
                    op,
                );
                assert_eq!(
                    matches!(commands.as_slice(), [DrawCommand::ClipRect { .. }]),
                    as_rect,
                    "{op:?} {radii:?}: {commands:?}"
                );

                let painted = |clip: &dyn Fn(&mut Canvas<'_>)| {
                    let mut surface = Surface::new_raster_n32_premul(20, 20).expect("surface");
                    let mut canvas = surface.canvas();
                    clip(&mut canvas);
                    canvas.draw_path(&everything, &paint);
                    drop(canvas);
                    surface.pixels().to_vec()
                };
                let ours = painted(&|canvas| clip_rounded(canvas, rect, &radii, op));
                let path =
                    painted(&|canvas| canvas.clip_path(&rounded_rect_path(rect, &radii), op, true));
                assert!(ours == path, "{op:?} {radii:?} covers something else");
            }
        }
    }

    #[test]
    fn a_square_rect_is_four_lines_and_its_bounds_are_the_rect() {
        // Mutation check: emitting a corner arc for a zero radius adds
        // verbs and rounds the bounds in.
        let path = rounded_rect_path(Rect::new(10.0, 20.0, 40.0, 30.0), &SQUARE);
        let bounds = path.bounds();
        assert_eq!(bounds.left, 10.0);
        assert_eq!(bounds.top, 20.0);
        assert_eq!(bounds.right, 50.0);
        assert_eq!(bounds.bottom, 50.0);
        assert!(
            path.contains(Point::new(30.0, 35.0)),
            "the interior is filled"
        );
    }

    #[test]
    fn a_rounded_corner_excludes_the_point_outside_its_arc() {
        // The M1 gate's "corner (0,0) is transparent past border-radius: 5px",
        // as pure geometry. Mutation check: dropping the arcs makes (1,1)
        // inside the path and the gate's corner assertion fails.
        let path = rounded_rect_path(Rect::new(0.0, 0.0, 40.0, 20.0), &[[5.0, 5.0]; 4]);
        assert!(
            !path.contains(Point::new(0.5, 0.5)),
            "inside a 5px corner arc"
        );
        assert!(
            path.contains(Point::new(20.0, 10.0)),
            "the centre is inside"
        );
        assert!(
            path.contains(Point::new(20.0, 0.5)),
            "the straight top edge is inside"
        );
    }

    #[test]
    fn radii_are_scaled_down_when_a_pair_overflows_its_edge() {
        // CSS Backgrounds L3 §5.5: f = min over all edges of edge/(r1+r2),
        // applied to EVERY radius when f < 1 -- even the three corners
        // whose own edge does not overflow.
        // Mutation check: scaling only the overflowing (bottom) pair by its
        // own edge ratio, instead of every corner by the global minimum
        // over all four edges, leaves the top-left corner at 5.0 instead
        // of 2.5.
        let scaled = clamp_radii(
            Rect::new(0.0, 0.0, 20.0, 20.0),
            [[5.0, 5.0], [15.0, 15.0], [10.0, 10.0], [30.0, 30.0]],
        );
        assert_eq!(scaled[0], [2.5, 2.5]);
        assert_eq!(scaled[1], [7.5, 7.5]);
        assert_eq!(scaled[2], [5.0, 5.0]);
        assert_eq!(scaled[3], [15.0, 15.0]);
    }

    #[test]
    fn inner_radii_shrink_by_the_adjacent_side_widths_and_floor_at_zero() {
        // CSS: the inner curve's radius is the outer radius minus the
        // adjacent border width, never negative.
        // Mutation check: subtracting the same side from rx and ry makes the
        // second assertion 3.0 instead of 1.0.
        let inner = inner_radii(
            &[[5.0, 5.0], [5.0, 5.0], [1.0, 1.0], [0.0, 0.0]],
            [4.0, 2.0, 3.0, 1.0],
        );
        assert_eq!(
            inner[0],
            [4.0, 1.0],
            "TL loses left width in x, top width in y"
        );
        assert_eq!(
            inner[1],
            [3.0, 1.0],
            "TR loses right width in x, top width in y"
        );
        assert_eq!(inner[2], [0.0, 0.0], "BR floors at zero");
        assert_eq!(inner[3], [0.0, 0.0]);
    }

    #[test]
    fn the_ring_between_two_rects_is_even_odd_and_hollow() {
        // Mutation check: leaving the fill type at Winding fills the hole,
        // so a 1px border would paint over the whole background.
        let ring = rounded_ring_path(
            Rect::new(0.0, 0.0, 40.0, 20.0),
            &SQUARE,
            Rect::new(2.0, 2.0, 36.0, 16.0),
            &SQUARE,
        );
        assert_eq!(ring.fill_type(), FillType::EvenOdd);
        assert!(ring.contains(Point::new(1.0, 10.0)), "the ring itself");
        assert!(
            !ring.contains(Point::new(20.0, 10.0)),
            "the hole is not filled"
        );
    }

    #[test]
    fn a_side_wedge_is_the_mitred_trapezoid_between_the_two_rects() {
        // Mutation check: emitting an axis-aligned rectangle instead of the
        // mitred trapezoid puts (1, 1) inside BOTH the top and the left
        // wedge, so adjacent border colours would overdraw each other.
        let outer = Rect::new(0.0, 0.0, 40.0, 20.0);
        let top = polygon(&side_wedge(outer, [4.0; 4], &SQUARE, Side::Top)).0;
        let left = polygon(&side_wedge(outer, [4.0; 4], &SQUARE, Side::Left)).0;
        assert!(top.contains(Point::new(20.0, 1.0)));
        assert!(!top.contains(Point::new(1.0, 10.0)));
        assert!(left.contains(Point::new(1.0, 10.0)));
        assert!(!left.contains(Point::new(20.0, 1.0)));
        // The mitre corner: (1, 1) belongs to exactly one of the two.
        assert_ne!(
            top.contains(Point::new(1.5, 1.0)),
            left.contains(Point::new(1.5, 1.0))
        );
    }

    #[test]
    fn geometry_never_panics_on_hostile_numbers() {
        let hostile = [
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            -50.0,
            0.0,
            1.0e30,
        ];
        for &v in &hostile {
            let rect = Rect::new(v, v, v, v);
            let radii = [[v, v]; 4];
            let _ = clamp_radii(rect, radii);
            let _ = inner_radii(&radii, [v; 4]);
            let _ = rounded_rect_path(rect, &radii);
            let _ = rounded_ring_path(rect, &radii, rect, &radii);
            for side in [Side::Top, Side::Right, Side::Bottom, Side::Left] {
                let _ = polygon(&side_wedge(rect, [v; 4], &radii, side));
            }
        }
    }
}
