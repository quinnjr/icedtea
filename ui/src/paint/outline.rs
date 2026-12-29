//! `outline-*`.
//!
//! An outline is an ordinary ring, but it lives outside the border box by
//! `outline-offset` (which may be negative, pulling it inside), it never
//! takes part in layout, and it carries its own radius derived from the
//! element's `border-radius` plus the offset.

use skia_rs_safe::canvas::Canvas;
use skia_rs_safe::path::{DashEffect, PathEffectRef};

use icedtea_icons::GRAPHIC_CONTRAST;

use crate::css::computed::ComputedStyle;
use crate::css::node::{Node, PseudoStates};
use crate::css::registry::Prop;
use crate::css::value::{Keyword, Rgba};
use crate::layout::{Allocation, Rect};
use crate::paint::border::is_visible_border_style;
use crate::paint::geometry::{inner_radii, rounded_rect_path, rounded_ring_path};
use crate::paint::{PaintCx, fill_paint};

/// The smallest rectangle containing `border_box` and the outline this
/// `width`, `offset`, `color` and `style` would paint.
///
/// `outline-offset` puts the ring *outside* the border box, so a buffer
/// sized to the border box clips a focus ring away entirely.
#[must_use]
pub fn outline_ink_rect(
    border_box: Rect,
    width: f32,
    offset: f32,
    color: Rgba,
    style: Keyword,
) -> Rect {
    if !width.is_finite() || width <= 0.0 || !is_visible_border_style(style) || color.a <= 0.0 {
        return border_box;
    }
    let offset = if offset.is_finite() { offset } else { 0.0 };
    let grow = (offset + width).max(0.0);
    Rect::new(
        border_box.x - grow,
        border_box.y - grow,
        border_box.width + grow * 2.0,
        border_box.height + grow * 2.0,
    )
}

/// The theme's selection colour; without one, the text colour of `style`.
#[must_use]
pub fn selection_color(style: &ComputedStyle, cx: &PaintCx<'_>) -> Rgba {
    let own = style.color();
    cx.colors
        .get("theme_selected_bg_color")
        .and_then(|color| color.resolve(&cx.color_ctx(own)))
        .unwrap_or(own)
}

/// The colour of the outline of `node`, that the theme has as `color`.
///
/// Of a selected row that is Adwaita's focus ring inside the row, in the colour
/// of the selection: it has a rule for a white one there, which its own rule
/// for the focus outweighs. One that does not show is drawn as the text is.
#[must_use]
pub fn outline_on(node: &Node, style: &ComputedStyle, offset: f32, color: Rgba) -> Rgba {
    let background: Rgba = style.get(Prop::BackgroundColor);
    let ring = PseudoStates::SELECTED | PseudoStates::FOCUS;
    let hidden = node.states().contains(ring)
        && offset < 0.0
        && color.a > 0.0
        && background.a >= 1.0
        && color.contrast_on(background) < GRAPHIC_CONTRAST;
    if hidden { style.color() } else { color }
}

/// Paint the focus ring of a widget the theme's own rules draw none for, just
/// inside `rect`: Adwaita's, in the theme's selection colour.
pub fn paint_focus_ring(
    canvas: &mut Canvas<'_>,
    rect: Rect,
    style: &ComputedStyle,
    cx: &PaintCx<'_>,
) {
    let selection = selection_color(style, cx);
    let alloc = Allocation {
        border_box: rect,
        content_box: rect,
        border: [0.0; 4],
        padding: [0.0; 4],
    };
    let color = Rgba {
        a: 0.7,
        ..selection
    };
    crate::scale::in_pixels(canvas, |canvas, scale| {
        let thick = scale.thickness(2.0);
        paint_outline(
            canvas,
            &scale.allocation(&alloc),
            thick,
            -thick,
            color,
            Keyword::Solid,
            &[[0.0; 2]; 4],
        );
    });
}

/// Paint one outline around `alloc`.
pub fn paint_outline(
    canvas: &mut Canvas<'_>,
    alloc: &Allocation,
    width: f32,
    offset: f32,
    color: Rgba,
    style: Keyword,
    radii: &[[f32; 2]; 4],
) {
    if !width.is_finite() || width <= 0.0 || !is_visible_border_style(style) || color.a <= 0.0 {
        return;
    }
    let offset = if offset.is_finite() { offset } else { 0.0 };
    let base = alloc.border_box;
    let outer = Rect::new(
        base.x - offset - width,
        base.y - offset - width,
        base.width + (offset + width) * 2.0,
        base.height + (offset + width) * 2.0,
    );
    if outer.is_empty() {
        return;
    }
    let grow = offset + width;
    // CSS UI L4 §4.3, and what GTK and Blink both render: the outline's
    // radii are the element's own *adjusted* by the offset, and "if the
    // border radius is 0 the corner is not rounded". Growing every radius
    // from zero put a rounded focus ring around a square-cornered element --
    // Adwaita's `outline-width: 2px; outline-offset: 2px` on a
    // `border-radius: 0` element came out with a 4px radius.
    let outer_radii: [[f32; 2]; 4] = std::array::from_fn(|i| {
        [
            if radii[i][0] > 0.0 {
                (radii[i][0] + grow).max(0.0)
            } else {
                0.0
            },
            if radii[i][1] > 0.0 {
                (radii[i][1] + grow).max(0.0)
            } else {
                0.0
            },
        ]
    });
    let inner = outer.inset([width; 4]);
    let inner_r = inner_radii(&outer_radii, [width; 4]);

    match style {
        Keyword::Double => {
            let third = width / 3.0;
            canvas.draw_path(
                &rounded_ring_path(
                    outer,
                    &outer_radii,
                    outer.inset([third; 4]),
                    &inner_radii(&outer_radii, [third; 4]),
                ),
                &fill_paint(color),
            );
            let start = outer.inset([third * 2.0; 4]);
            canvas.draw_path(
                &rounded_ring_path(
                    start,
                    &inner_radii(&outer_radii, [third * 2.0; 4]),
                    inner,
                    &inner_r,
                ),
                &fill_paint(color),
            );
        }
        Keyword::Dotted | Keyword::Dashed => {
            // As in `border.rs`: a round-capped dash of length `width`
            // already spans `2 * width`, so `[width, width]` merges every
            // dot into its neighbour and renders as solid.
            let (on, off) = if matches!(style, Keyword::Dotted) {
                (0.0, width * 2.0)
            } else {
                (width * 3.0, width * 2.0)
            };
            let centre = outer.inset([width / 2.0; 4]);
            let path = rounded_rect_path(centre, &inner_radii(&outer_radii, [width / 2.0; 4]));
            let mut paint = fill_paint(color);
            paint.set_style(skia_rs_safe::paint::Style::Stroke);
            paint.set_stroke_width(width);
            paint.set_stroke_cap(if matches!(style, Keyword::Dotted) {
                skia_rs_safe::paint::StrokeCap::Round
            } else {
                skia_rs_safe::paint::StrokeCap::Butt
            });
            if let Some(dash) = DashEffect::new(vec![on, off], 0.0) {
                let effect: PathEffectRef = std::sync::Arc::new(dash);
                paint.set_path_effect(Some(effect));
            }
            canvas.draw_path(&path, &paint);
        }
        // `wavy`, `groove`, `ridge`, `inset`, `outset` and `solid` are all
        // drawn solid in M2 -- the spec's ruling for `wavy`, and what GTK
        // itself renders for the emboss styles.
        _ => {
            canvas.draw_path(
                &rounded_ring_path(outer, &outer_radii, inner, &inner_r),
                &fill_paint(color),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::paint_outline;
    use crate::css::value::{Keyword, Rgba};
    use crate::layout::{Allocation, Rect};
    use skia_rs_safe::canvas::Surface;
    use skia_rs_safe::core::Color;

    fn blue() -> Rgba {
        Rgba {
            r: 0.0,
            g: 0.0,
            b: 1.0,
            a: 1.0,
        }
    }

    fn painted(width: f32, offset: f32, style: Keyword, radii: [[f32; 2]; 4]) -> Surface {
        let border_box = Rect::new(20.0, 15.0, 20.0, 10.0);
        let alloc = Allocation {
            border_box,
            content_box: border_box,
            border: [0.0; 4],
            padding: [0.0; 4],
        };
        let mut surface = Surface::new_raster_n32_premul(60, 40).expect("raster surface");
        surface.canvas().clear(Color::TRANSPARENT);
        {
            let mut canvas = surface.canvas();
            paint_outline(&mut canvas, &alloc, width, offset, blue(), style, &radii);
        }
        surface
    }

    fn pixel(surface: &Surface, x: i32, y: i32) -> Color {
        surface.pixel_buffer().get_pixel(x, y).expect("pixel")
    }

    #[test]
    fn an_outline_sits_outside_the_border_box_by_its_offset() {
        // Adwaita draws focus rings as `outline: 2px solid; outline-offset:
        // -3px` and positive offsets elsewhere. Mutation check: ignoring the
        // offset paints at y == 14 instead of y == 11.
        let surface = painted(2.0, 3.0, Keyword::Solid, [[0.0, 0.0]; 4]);
        assert_eq!(pixel(&surface, 30, 11), Color(0xFF00_00FF));
        assert_eq!(
            pixel(&surface, 30, 14).alpha(),
            0,
            "the offset gap is clear"
        );
        assert_eq!(
            pixel(&surface, 30, 20).alpha(),
            0,
            "the box itself is untouched"
        );
    }

    #[test]
    fn a_negative_offset_pulls_the_outline_inside_the_box() {
        // Mutation check: clamping the offset at zero puts nothing at y == 16
        // (a clamped ring sits at y in [13, 15) instead, per the un-clamped
        // band computed below).
        let surface = painted(2.0, -3.0, Keyword::Solid, [[0.0, 0.0]; 4]);
        assert_eq!(pixel(&surface, 30, 16), Color(0xFF00_00FF));
    }

    #[test]
    fn a_zero_width_or_invisible_style_paints_nothing() {
        for (w, style) in [
            (0.0, Keyword::Solid),
            (3.0, Keyword::None),
            (3.0, Keyword::Hidden),
        ] {
            let surface = painted(w, 0.0, style, [[0.0, 0.0]; 4]);
            assert_eq!(pixel(&surface, 30, 14).alpha(), 0);
        }
    }

    #[test]
    fn a_wavy_outline_renders_as_solid_rather_than_disappearing() {
        // The spec's ruling: `wavy` is drawn solid in M2. Mutation check:
        // falling through to "unknown -> nothing" loses the focus ring.
        let surface = painted(2.0, 0.0, Keyword::Wavy, [[0.0, 0.0]; 4]);
        assert_eq!(pixel(&surface, 30, 14), Color(0xFF00_00FF));
    }

    #[test]
    fn a_square_cornered_box_gets_a_square_focus_ring() {
        // F68. Adwaita's `outline-width: 2px; outline-offset: 2px` on a
        // `border-radius: 0` element must stay square; growing every radius
        // from zero gave it a 4px rounded ring.
        // Mutation check: restoring the unconditional grow clears (16, 11).
        let surface = painted(2.0, 2.0, Keyword::Solid, [[0.0, 0.0]; 4]);
        // The outline's own outer corner: border box (20, 15), grown by
        // offset 2 + width 2 -> (16, 11).
        assert_eq!(
            pixel(&surface, 16, 11),
            Color(0xFF00_00FF),
            "the outline's corner pixel is square"
        );
    }

    #[test]
    fn a_rounded_box_still_gets_a_rounded_focus_ring() {
        // The other half of F68: a *non-zero* radius is still grown by the
        // offset plus the width, so the corner pixel is outside the arc.
        let surface = painted(2.0, 2.0, Keyword::Solid, [[6.0, 6.0]; 4]);
        assert_eq!(
            pixel(&surface, 16, 11).alpha(),
            0,
            "a 10px outer radius clears the corner pixel"
        );
    }

    #[test]
    fn a_dotted_outline_leaves_gaps_between_its_dots() {
        // F64's sibling. `[width, width]` with round caps makes every dot
        // span its whole period, so a dotted outline was pixel-identical to
        // a solid one. Mutation check: restoring `(width, width)` inks every
        // pixel of the top edge and this assertion fails.
        let surface = painted(4.0, 0.0, Keyword::Dotted, [[0.0, 0.0]; 4]);
        let top = (20..40).map(|x| pixel(&surface, x, 12).alpha());
        assert!(top.clone().any(|a| a > 0), "the dots are drawn");
        assert!(
            top.into_iter().any(|a| a == 0),
            "and there are gaps between them"
        );
    }

    #[test]
    fn outline_painting_never_panics_on_hostile_numbers() {
        for &v in &[f32::NAN, f32::INFINITY, -1.0e9, 1.0e9] {
            let _ = painted(v, v, Keyword::Solid, [[v, v]; 4]);
            let _ = painted(v, v, Keyword::Dashed, [[v, v]; 4]);
        }
    }
}
