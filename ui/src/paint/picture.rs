//! Images, at the size that they have on the screen.
//!
//! `Canvas::draw_image_rect` takes the nearest pixel. At scale 1 that is what an image of the
//! wrong size gets, and many are of the right one. At any other it would leave out rows, or have
//! some twice, of all of them.

use std::cell::RefCell;

use skia_rs_safe::canvas::Canvas;
use skia_rs_safe::codec::{Image, SamplingOptions};
use skia_rs_safe::core::{IRect, Rect as SkRect};
use skia_rs_safe::paint::Paint;

use crate::layout::Rect;
use crate::scale::in_pixels;

/// The most bytes that are kept of images in another size than they have. Larger ones are made
/// each time.
const MOST_KEPT: usize = 16 * 1024 * 1024;

/// An image, what of it, and the size it was made in.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Key {
    image: usize,
    part: [i32; 4],
    size: (i32, i32),
}

thread_local! {
    /// The last ones that were drawn, the latest at the end.
    static KEPT: RefCell<Vec<(Key, Image)>> = const { RefCell::new(Vec::new()) };
}

fn bytes((width, height): (i32, i32)) -> usize {
    let side = |side: i32| usize::try_from(side).unwrap_or(0);
    side(width).saturating_mul(side(height)).saturating_mul(4)
}

/// `part` of `image` in `size` px.
fn resized(image: &Image, part: IRect, size: (i32, i32)) -> Option<Image> {
    let key = Key {
        image: image.unique_id(),
        part: [part.left, part.top, part.right, part.bottom],
        size,
    };
    KEPT.with_borrow_mut(|kept| {
        if let Some(at) = kept.iter().position(|(is, _)| *is == key) {
            let found = kept.remove(at);
            let image = found.1.clone();
            kept.push(found);
            return Some(image);
        }
        let whole = IRect::new(0, 0, image.width(), image.height());
        let part = if part == whole {
            image.clone()
        } else {
            image.make_subset(&SkRect::from_xywh(
                part.left as f32,
                part.top as f32,
                part.width() as f32,
                part.height() as f32,
            ))?
        };
        let made = part.make_scaled_with(size.0, size.1, SamplingOptions::Linear)?;
        kept.push((key, made.clone()));
        let mut room = MOST_KEPT;
        let mut first = kept.len();
        while first > 0 && bytes(kept[first - 1].0.size) <= room {
            first -= 1;
            room -= bytes(kept[first].0.size);
        }
        kept.drain(..first);
        Some(made)
    })
}

/// Draw `part` of `image`, or all, into `to`, with `canvas` in pixels of the buffer.
pub(crate) fn draw_part(
    canvas: &mut Canvas<'_>,
    image: &Image,
    part: Option<&IRect>,
    to: Rect,
    paint: Option<&Paint>,
) {
    if crate::scale::painting().is_one() || to.is_empty() {
        canvas.draw_image_rect(image, part, &to.to_skia(), paint);
        return;
    }
    let part = part
        .copied()
        .unwrap_or_else(|| IRect::new(0, 0, image.width(), image.height()));
    #[allow(clippy::cast_possible_truncation, reason = "`as` keeps to the range")]
    let size = (
        (to.width.round() as i32).max(1),
        (to.height.round() as i32).max(1),
    );
    let is_made = (part.width(), part.height()) != size && bytes(size) <= MOST_KEPT * 4;
    match is_made.then(|| resized(image, part, size)).flatten() {
        Some(made) => canvas.draw_image_rect(&made, None, &to.to_skia(), paint),
        None => canvas.draw_image_rect(image, Some(&part), &to.to_skia(), paint),
    }
}

/// Draw `image` into `to`, which is in the pixels of the surface.
pub(crate) fn draw(canvas: &mut Canvas<'_>, image: &Image, to: Rect, paint: &Paint) {
    in_pixels(canvas, |canvas, scale| {
        draw_part(canvas, image, None, scale.inside(to), Some(paint));
    });
}
