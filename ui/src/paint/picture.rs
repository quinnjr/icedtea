//! Images, at the size that they have on the screen.
//!
//! `Canvas::draw_image_rect` takes the nearest pixel. An image that is larger than it is shown
//! would lose the lines that this leaves out: it is averaged. At scale 1 one that is smaller gets
//! just that, and many are of the right size. At any other it would have some rows twice, of all of
//! them.

use std::cell::RefCell;

use icedtea_contract::Pixels;
use skia_rs_safe::canvas::Canvas;
use skia_rs_safe::codec::{Image, ImageInfo, SamplingOptions};
use skia_rs_safe::core::{AlphaType, ColorType, IRect, Rect as SkRect};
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

/// `part` of `image` in `size` px, or in what it has where that is less: each of these is the
/// average of the area that it stands for.
fn averaged(image: &Image, part: IRect, size: (i32, i32)) -> Option<Image> {
    let whole = |side: i32| u32::try_from(side).ok();
    let (width, height) = (whole(part.width())?, whole(part.height())?);
    let row = width as usize * 4;
    let mut rgba = vec![0; row * height as usize];
    let info = rgba_info(width, height)?;
    if !image.read_pixels(&info, &mut rgba, row, part.left, part.top) {
        return None;
    }
    let (across, down) = (whole(size.0)?.min(width), whole(size.1)?.min(height));
    let small = Pixels::new(width, height, rgba)?.shrunk(across, down)?;
    Image::from_raster_data(&rgba_info(across, down)?, small.rgba(), across as usize * 4)
}

/// Rows of [`Pixels`], as the renderer has it.
pub(crate) fn rgba_info(width: u32, height: u32) -> Option<ImageInfo> {
    Some(ImageInfo::new(
        i32::try_from(width).ok()?,
        i32::try_from(height).ok()?,
        ColorType::Rgba8888,
        AlphaType::Unpremul,
    ))
}

/// How many images are kept. One that a program sends anew all the time is never asked for again.
const MOST_IMAGES: usize = 256;

/// Whether `part` is to be averaged to be in `size` px. Not if that is so much that it takes long,
/// or would be made anew for each frame.
fn is_averaged(part: IRect, size: (i32, i32)) -> bool {
    (size.0 < part.width() || size.1 < part.height())
        && bytes(size) <= MOST_KEPT
        && bytes((part.width(), part.height())) <= MOST_KEPT * 4
}

/// `part` of `image` in `size` px. At scale 1 one that is to get larger is left to the canvas.
fn resized(image: &Image, part: IRect, size: (i32, i32)) -> Option<Image> {
    let key = Key {
        image: image.unique_id(),
        part: [part.left, part.top, part.right, part.bottom],
        size,
    };
    KEPT.with_borrow_mut(|kept| {
        if let Some(at) = kept.iter().rposition(|(is, _)| *is == key) {
            let found = kept.remove(at);
            let image = found.1.clone();
            kept.push(found);
            return Some(image);
        }
        let whole = IRect::new(0, 0, image.width(), image.height());
        let small = is_averaged(part, size).then(|| averaged(image, part, size));
        let part = if let Some(small) = small.flatten() {
            small
        } else if part == whole {
            image.clone()
        } else {
            image.make_subset(&SkRect::from_xywh(
                part.left as f32,
                part.top as f32,
                part.width() as f32,
                part.height() as f32,
            ))?
        };
        let is_done = crate::scale::painting().is_one() || (part.width(), part.height()) == size;
        let made = if is_done {
            part
        } else {
            part.make_scaled_with(size.0, size.1, SamplingOptions::Linear)?
        };
        kept.push((key, made.clone()));
        let mut room = MOST_KEPT;
        let mut first = kept.len();
        while first > 0 && kept.len() - first < MOST_IMAGES && bytes(kept[first - 1].0.size) <= room
        {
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
    if to.is_empty() {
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
    let is_made = if crate::scale::painting().is_one() {
        is_averaged(part, size)
    } else {
        (part.width(), part.height()) != size && bytes(size) <= MOST_KEPT * 4
    };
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

#[cfg(test)]
mod tests {
    use super::*;

    /// What was made smaller is not made again for the next frame.
    // Mutation check: do not keep what was made.
    #[test]
    fn a_smaller_image_is_made_once() {
        let info = rgba_info(64, 64).expect("a size");
        let image = Image::from_raster_data(&info, &[90; 64 * 64 * 4], 64 * 4).expect("an image");
        let whole = IRect::new(0, 0, 64, 64);
        for scale in [120, 180, 240].map(crate::scale::Scale::from_120ths) {
            crate::scale::with_painting(scale, || {
                let made = [(); 2].map(|()| resized(&image, whole, (16, 16)).expect("made"));
                assert_eq!((made[0].width(), made[0].height()), (16, 16));
                assert_eq!(made[0].unique_id(), made[1].unique_id(), "{scale:?}");
            });
        }
    }

    /// An icon that a program sends anew all the time does not fill what is kept.
    // Mutation check: limit the bytes only.
    #[test]
    fn only_the_last_images_are_kept() {
        let info = rgba_info(64, 64).expect("a size");
        let whole = IRect::new(0, 0, 64, 64);
        let mut sent = (0..MOST_IMAGES + 9)
            .map(|_| Image::from_raster_data(&info, &[90; 64 * 64 * 4], 64 * 4).expect("an image"));
        let first = sent.next().expect("one");
        let made = resized(&first, whole, (16, 16)).expect("made");
        for image in sent {
            resized(&image, whole, (16, 16)).expect("made");
        }
        assert_eq!(KEPT.with_borrow(Vec::len), MOST_IMAGES);
        let again = resized(&first, whole, (16, 16)).expect("made");
        assert_ne!(made.unique_id(), again.unique_id());
    }
}
