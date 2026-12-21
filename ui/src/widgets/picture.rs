//! `GtkPicture` — `Kind::Picture`, CSS node `picture`.
//!
//! ```text
//! picture
//! ```
//!
//! A picture is a decoded image file, not a themed icon: it goes through
//! [`crate::decode`], which checks what a file declares before decoding it. A
//! truncated or hostile file yields `None`, logged once, and the node paints
//! only its box.

use std::path::Path;
use std::rc::Rc;
use std::sync::Once;

use skia_rs_safe::canvas::Canvas;
use skia_rs_safe::paint::Paint;

use crate::css::computed::ComputedStyle;
use crate::css::node::Node;
use crate::decode::{self, Bounds};
use crate::layout::{Allocation, Rect};
use crate::untrusted_svg;
use crate::view::controller::{Controller, Event, EventCx, PaintCx};
use crate::view::{BuildCx, Kind, Prop, PropName, Props, View};
use crate::widgets::{ContentFit, PictureSource, WidgetEnum};

static DECODE_WARNED: Once = Once::new();

// A single shared table: `encode_bytes_key` and `decode_bytes_key` must see
// the same entries, which two separate `thread_local!` items (even with the
// same name, in different functions) would not (plan reconciliation).
thread_local! {
    static BYTES_TABLE: std::cell::RefCell<Vec<&'static [u8]>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// A `GtkPicture` showing the image file at `path`.
#[must_use]
pub fn picture<Msg: Clone + 'static>(path: &Path) -> View<Msg> {
    View::new(Kind::Picture).prop(
        PropName::Paintable,
        Prop::Str(Rc::from(path.to_string_lossy().as_ref())),
    )
}

/// A `GtkPicture` over already-loaded encoded bytes, for tests and embedded
/// assets.
#[must_use]
pub fn picture_from_bytes<Msg: Clone + 'static>(bytes: &'static [u8]) -> View<Msg> {
    View::new(Kind::Picture).prop(
        PropName::Paintable,
        Prop::Classes(Rc::from(vec![Rc::from(encode_bytes_key(bytes).as_str())])),
    )
}

/// The largest side a [`DecodedPicture`] keeps, in pixels: a larger source
/// is scaled down to fit (aspect kept), since a picture is drawn into a box
/// far smaller than this anyway.
pub const MAX_DECODED_SIDE: u32 = 1024;

pub use crate::decode::{MAX_SOURCE_PIXELS, MAX_SOURCE_SIDE, source_fits};

/// `image`, scaled down to fit [`MAX_DECODED_SIDE`] on both sides (aspect
/// kept, each side at least one pixel) when it is larger.
fn bounded(image: skia_rs_safe::codec::Image) -> Option<skia_rs_safe::codec::Image> {
    let (w, h) = (image.width(), image.height());
    let max = MAX_DECODED_SIDE as i32;
    if w <= max && h <= max {
        return Some(image);
    }
    let scale = f64::from(max) / f64::from(w.max(h));
    let side = |s: i32| ((f64::from(s) * scale).round() as i32).clamp(1, max);
    image.make_scaled_with(
        side(w),
        side(h),
        skia_rs_safe::codec::SamplingOptions::Linear,
    )
}

/// The largest file [`DecodedPicture::from_file`] reads, in bytes.
const MAX_PICTURE_FILE: u64 = 8 * 1024 * 1024;

/// An image decoded once and drawn at any size by [`picture_sized`].
///
/// [`picture`] decodes its file every time its node is built and lays out at
/// the image's own size; a caller showing one small image per row of
/// untrusted content (a notification's icon) decodes once, keeps this
/// handle, and draws it into a fixed box. `Send + Sync`: decode on a worker
/// thread and hand the result to the UI thread.
#[derive(Clone)]
pub struct DecodedPicture(std::sync::Arc<Picture>);

struct Picture {
    image: skia_rs_safe::codec::Image,
    /// [`Picture::image`] averaged down to the size it was last drawn at, so
    /// that a settled surface does it once.
    small: std::sync::Mutex<Option<skia_rs_safe::codec::Image>>,
}

impl Picture {
    /// The image to draw into `width` x `height` pixels of the screen.
    fn at(&self, width: i32, height: i32) -> skia_rs_safe::codec::Image {
        let (width, height) = (width.max(1), height.max(1));
        if width >= self.image.width() || height >= self.image.height() {
            return self.image.clone();
        }
        let mut small = self.small.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(small) = small.as_ref()
            && (small.width(), small.height()) == (width, height)
        {
            return small.clone();
        }
        *small = averaged(&self.image, width, height);
        small.clone().unwrap_or_else(|| self.image.clone())
    }
}

/// `image` made smaller, every pixel of it counting.
///
/// `Canvas::draw_image_rect` takes the nearest pixel, which leaves out more
/// than half the rows and columns of a 48 px icon drawn at 20 px, and with
/// them the thin strokes icons are made of. Here each pixel of the result is
/// an average of the source around its place, weighted by how near it is.
fn averaged(
    image: &skia_rs_safe::codec::Image,
    width: i32,
    height: i32,
) -> Option<skia_rs_safe::codec::Image> {
    use skia_rs_safe::codec::ImageInfo;
    use skia_rs_safe::core::{AlphaType, ColorType};
    // For each of `to` pixels, those of `from` it is made of, weights adding
    // up to one.
    let weights = |from: i32, to: i32| -> Vec<Vec<(i32, f32)>> {
        let reach = from as f32 / to as f32;
        (0..to)
            .map(|index| {
                let centre = (index as f32 + 0.5) * reach;
                let first = ((centre - reach).floor() as i32).max(0);
                let end = ((centre + reach).ceil() as i32).min(from);
                let mut near: Vec<(i32, f32)> = (first..end)
                    .map(|at| (at, reach - (at as f32 + 0.5 - centre).abs()))
                    .filter(|(_, weight)| *weight > 0.0)
                    .collect();
                let total: f32 = near.iter().map(|(_, weight)| weight).sum();
                near.iter_mut().for_each(|(_, weight)| *weight /= total);
                near
            })
            .collect()
    };
    let columns = weights(image.width(), width);
    let premultiplied = image.alpha_type() == AlphaType::Premul;
    // Across first and then down, on premultiplied colours: what cannot be
    // seen lends no colour to what can.
    let across: Vec<Vec<[f32; 4]>> = (0..image.height())
        .map(|y| {
            columns
                .iter()
                .map(|near| {
                    let mut sum = [0.0; 4];
                    for &(x, weight) in near {
                        let Some(pixel) = image.read_pixel(x, y) else {
                            continue;
                        };
                        let pixel = if premultiplied { pixel } else { pixel.premul() };
                        for (sum, part) in sum.iter_mut().zip([pixel.r, pixel.g, pixel.b, pixel.a])
                        {
                            *sum += part * weight;
                        }
                    }
                    sum
                })
                .collect()
        })
        .collect();
    let mut pixels = Vec::with_capacity(width as usize * height as usize * 4);
    for near in weights(image.height(), height) {
        let mut row = vec![[0.0f32; 4]; columns.len()];
        for (y, weight) in near {
            for (sum, pixel) in row.iter_mut().zip(&across[y as usize]) {
                for (sum, part) in sum.iter_mut().zip(pixel) {
                    *sum += part * weight;
                }
            }
        }
        pixels.extend(
            row.iter()
                .flatten()
                .map(|part| (part * 255.0).round() as u8),
        );
    }
    let info = ImageInfo::new(width, height, ColorType::Rgba8888, AlphaType::Premul);
    skia_rs_safe::codec::Image::from_raster_data_owned(info, pixels, width as usize * 4)
}

const _: fn() = || {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<DecodedPicture>();
};

impl std::fmt::Debug for DecodedPicture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DecodedPicture")
            .field("width", &self.width())
            .field("height", &self.height())
            .finish()
    }
}

impl DecodedPicture {
    fn new(image: skia_rs_safe::codec::Image) -> Self {
        DecodedPicture(std::sync::Arc::new(Picture {
            image,
            small: std::sync::Mutex::new(None),
        }))
    }

    /// Tightly packed 8-bit RGBA rows with straight (not premultiplied)
    /// alpha. `None` for an empty image, one past [`source_fits`], or too
    /// few bytes; one larger than [`MAX_DECODED_SIDE`] is scaled down.
    #[must_use]
    pub fn from_rgba(width: u32, height: u32, rgba: &[u8]) -> Option<Self> {
        use skia_rs_safe::codec::ImageInfo;
        use skia_rs_safe::core::{AlphaType, ColorType};
        if !source_fits(width, height) {
            return None;
        }
        let row = width as usize * 4;
        let len = row * height as usize;
        let pixels = rgba.get(..len)?;
        let info = ImageInfo::new(
            i32::try_from(width).ok()?,
            i32::try_from(height).ok()?,
            ColorType::Rgba8888,
            AlphaType::Unpremul,
        );
        let image = skia_rs_safe::codec::Image::from_raster_data(&info, pixels, row)?;
        Some(DecodedPicture::new(bounded(image)?))
    }

    /// An encoded image file (PNG, JPEG, GIF, WebP, BMP, ICO). `None` for a
    /// file that is missing, not a regular file, larger than a few MiB,
    /// undecodable, or that declares an image past [`source_fits`]; one
    /// larger than [`MAX_DECODED_SIDE`] is scaled down.
    ///
    /// The path often comes from another process, so the read is bounded:
    /// the open is non-blocking (a FIFO with no writer, or a device, would
    /// otherwise never return), only a regular file is read, and the
    /// header's declared size is checked before a single pixel is decoded (a
    /// small file can declare a huge canvas). A regular file on a stalled
    /// filesystem (a hung network or FUSE mount) can still block the read:
    /// call this off the UI thread, with a deadline the caller enforces.
    #[must_use]
    pub fn from_file(path: &Path) -> Option<Self> {
        let bytes = read_bounded(path)?;
        let image = decode::decode(&bytes, Bounds::UNTRUSTED)?;
        Some(DecodedPicture::new(bounded(image)?))
    }

    /// An SVG file, rendered into a `px` x `px` square (aspect kept, as the
    /// toolkit renders an icon), `px` clamped to [`MAX_DECODED_SIDE`]. The
    /// file is read as [`DecodedPicture::from_file`] reads, and parsed under
    /// the icon renderer's depth and node budget. `None` for a file that is
    /// unreadable or not an SVG document, or for a document that is not
    /// plain vector work (an embedded image, a reference outside itself), or
    /// whose drawing at `px` would cost more than a bounded amount of work.
    /// Call it off the UI thread, as [`DecodedPicture::from_file`].
    #[must_use]
    pub fn from_svg_file(path: &Path, px: i32) -> Option<Self> {
        let bytes = read_bounded(path)?;
        let px = px.clamp(1, MAX_DECODED_SIDE as i32);
        let text = String::from_utf8_lossy(&bytes);
        if !untrusted_svg::text_fits(&text) {
            return None;
        }
        let dom = untrusted_svg::tame(crate::icons::svg_parse_logged(path, &text)?, px)?;
        // Not a symbolic icon: the palette is never consulted.
        let palette = crate::icons::Palette::for_color(crate::css::value::Rgba::TRANSPARENT);
        let image = crate::icons::render::render_dom(&dom, px, false, &palette)?;
        Some(DecodedPicture::new(image))
    }

    #[must_use]
    pub fn width(&self) -> i32 {
        self.0.image.width()
    }

    #[must_use]
    pub fn height(&self) -> i32 {
        self.0.image.height()
    }
}

/// A file's bytes, read with the bounds [`DecodedPicture::from_file`]
/// documents: a regular file only, opened non-blocking, at most
/// `MAX_PICTURE_FILE` bytes.
fn read_bounded(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    // Not even opened unless it is a regular file: opening a device node
    // can act (power a camera, toggle a serial line). The check after
    // the open covers a swap in between.
    if !std::fs::metadata(path).is_ok_and(|meta| meta.is_file()) {
        return None;
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_PICTURE_FILE {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_PICTURE_FILE + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_PICTURE_FILE {
        return None;
    }
    Some(bytes)
}

/// A `width` x `height` box showing `picture` scaled to fit, aspect kept and
/// centred: never laid out at the image's own size.
#[must_use]
pub fn picture_sized<Msg: Clone + 'static>(
    picture: &DecodedPicture,
    width: i32,
    height: i32,
) -> View<Msg> {
    use crate::widgets::drawing_area::{DrawingAreaExt as _, drawing_area};
    let picture = picture.clone();
    drawing_area(
        move |canvas: &mut Canvas<'_>, rect: Rect, _cx: &mut PaintCx<'_>| {
            let dest = contain(rect, picture.width() as f32, picture.height() as f32);
            if !dest.is_empty() {
                let on_screen = canvas.total_matrix().map_rect(&dest.to_skia());
                let image = picture.0.at(
                    on_screen.width().round() as i32,
                    on_screen.height().round() as i32,
                );
                canvas.draw_image_rect(&image, None, &dest.to_skia(), Some(&Paint::new()));
            }
        },
    )
    .content_width(width)
    .content_height(height)
}

/// `image_w` x `image_h` scaled to fit inside `content`, aspect kept, centred.
fn contain(content: Rect, image_w: f32, image_h: f32) -> Rect {
    if image_w <= 0.0 || image_h <= 0.0 || content.is_empty() {
        return Rect::zero();
    }
    let scale = (content.width / image_w).min(content.height / image_h);
    let (w, h) = (image_w * scale, image_h * scale);
    Rect::new(
        content.x + (content.width - w) / 2.0,
        content.y + (content.height - h) / 2.0,
        w,
        h,
    )
}

/// Register `bytes` in the process-wide byte-source table and return its key.
///
/// `Prop` has no byte-slice variant and must stay `PartialEq`-cheap, so an
/// embedded image is addressed by a stable key derived from its pointer and
/// length. The table only ever grows by one entry per distinct `&'static [u8]`.
fn encode_bytes_key(bytes: &'static [u8]) -> String {
    BYTES_TABLE.with(|table| {
        let mut table = table.borrow_mut();
        let index = table
            .iter()
            .position(|entry| std::ptr::eq(*entry, bytes))
            .unwrap_or_else(|| {
                table.push(bytes);
                table.len() - 1
            });
        format!("bytes:{index}")
    })
}

/// Look a key produced by [`encode_bytes_key`] back up.
fn decode_bytes_key(key: &str) -> Option<&'static [u8]> {
    let index: usize = key.strip_prefix("bytes:")?.parse().ok()?;
    BYTES_TABLE.with(|table| table.borrow().get(index).copied())
}

/// `GtkPicture`'s own setters.
pub trait PictureExt<Msg>: Sized {
    /// `GtkPicture:content-fit`.
    fn content_fit(self, fit: ContentFit) -> Self;
    /// `GtkPicture:can-shrink`.
    fn can_shrink(self, on: bool) -> Self;
    /// `GtkPicture:alternative-text`.
    fn alternative_text(self, text: &str) -> Self;
}

impl<Msg: Clone + 'static> PictureExt<Msg> for View<Msg> {
    fn content_fit(self, fit: ContentFit) -> Self {
        self.prop(PropName::Fit, fit.to_prop())
    }
    fn can_shrink(self, on: bool) -> Self {
        self.prop(PropName::Selectable, Prop::Bool(on))
    }
    fn alternative_text(self, text: &str) -> Self {
        self.prop(PropName::Tooltip, Prop::Str(Rc::from(text)))
    }
}

/// `Kind::Picture`'s controller.
pub struct PictureC {
    /// Where the pixels came from.
    pub source: PictureSource,
    /// The decoded image, `None` when the source is missing or undecodable.
    pub decoded: Option<Rc<skia_rs_safe::codec::Image>>,
    /// How the image fills the widget.
    pub fit: ContentFit,
}

impl PictureC {
    /// Decode `source`, never panicking. A failure logs once and yields `None`.
    fn decode(source: &PictureSource) -> Option<Rc<skia_rs_safe::codec::Image>> {
        let bytes: Vec<u8> = match source {
            PictureSource::None => return None,
            PictureSource::File(path) => std::fs::read(path.as_ref()).ok()?,
            PictureSource::Bytes(bytes) => bytes.to_vec(),
        };
        let image = decode::decode(&bytes, Bounds::CHOSEN);
        if image.is_none() {
            DECODE_WARNED.call_once(|| {
                tracing::warn!("a picture source could not be decoded; nothing is drawn");
            });
        }
        image.map(Rc::new)
    }

    fn source_from(props: &Props) -> PictureSource {
        match props.get(PropName::Paintable) {
            Some(Prop::Str(path)) => PictureSource::File(Rc::from(Path::new(path.as_ref()))),
            Some(Prop::Classes(keys)) => keys
                .first()
                .and_then(|key| decode_bytes_key(key))
                .map_or(PictureSource::None, |bytes| {
                    PictureSource::Bytes(Rc::from(bytes))
                }),
            _ => PictureSource::None,
        }
    }

    /// The destination rect for `fit` inside `content`.
    fn dest(&self, content: Rect, image_w: f32, image_h: f32) -> Rect {
        if image_w <= 0.0 || image_h <= 0.0 || content.is_empty() {
            return Rect::zero();
        }
        let scale = match self.fit {
            ContentFit::Fill => {
                return content;
            }
            ContentFit::Contain => (content.width / image_w).min(content.height / image_h),
            ContentFit::Cover => (content.width / image_w).max(content.height / image_h),
            ContentFit::ScaleDown => (content.width / image_w)
                .min(content.height / image_h)
                .min(1.0),
        };
        let (w, h) = (image_w * scale, image_h * scale);
        Rect::new(
            content.x + (content.width - w) / 2.0,
            content.y + (content.height - h) / 2.0,
            w,
            h,
        )
    }
}

impl<Msg: Clone + 'static> Controller<Msg> for PictureC {
    fn kind(&self) -> Kind {
        Kind::Picture
    }

    fn build(_node: &Node, props: &Props, _cx: &mut BuildCx<'_>) -> Self {
        let source = Self::source_from(props);
        PictureC {
            decoded: Self::decode(&source),
            source,
            fit: ContentFit::from_prop(props.get(PropName::Fit), ContentFit::Contain),
        }
    }

    fn set_prop(&mut self, _node: &Node, name: PropName, value: &Prop, _cx: &mut BuildCx<'_>) {
        match name {
            PropName::Paintable => {
                let mut props = Props::default();
                props.set(PropName::Paintable, value.clone());
                self.source = Self::source_from(&props);
                self.decoded = Self::decode(&self.source);
            }
            PropName::Fit => self.fit = ContentFit::from_prop(Some(value), self.fit),
            _ => {}
        }
    }

    fn on_event(&mut self, _ev: &Event, _cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        Vec::new()
    }

    fn measure(
        &mut self,
        _available: (Option<f32>, Option<f32>),
        _cx: &mut BuildCx<'_>,
    ) -> Option<(f32, f32)> {
        self.decoded
            .as_ref()
            .map(|image| (image.width() as f32, image.height() as f32))
    }

    fn paint(
        &mut self,
        canvas: &mut Canvas<'_>,
        alloc: &Allocation,
        _style: &ComputedStyle,
        _cx: &mut PaintCx<'_>,
    ) -> bool {
        let Some(image) = self.decoded.as_ref() else {
            return false;
        };
        let dest = self.dest(
            alloc.content_box,
            image.width() as f32,
            image.height() as f32,
        );
        if dest.is_empty() {
            return false;
        }
        canvas.draw_image_rect(image, None, &dest.to_skia(), Some(&Paint::new()));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgba_pixels_decode_within_bounds_only() {
        let pixels = vec![0xffu8; 4 * 4 * 4];
        let picture = DecodedPicture::from_rgba(4, 4, &pixels).expect("a 4x4 image");
        assert_eq!((picture.width(), picture.height()), (4, 4));
        assert!(
            DecodedPicture::from_rgba(4, 4, &pixels[..63]).is_none(),
            "too few bytes"
        );
        assert!(DecodedPicture::from_rgba(0, 4, &pixels).is_none(), "empty");
        let side = MAX_SOURCE_SIDE + 1;
        assert!(
            DecodedPicture::from_rgba(side, 1, &vec![0u8; side as usize * 4]).is_none(),
            "past the source bound"
        );
        assert!(!source_fits(4096, 4097), "past the pixel bound");
    }

    /// A 24-bit BMP, white.
    fn bmp(width: u32, height: u32) -> Vec<u8> {
        let row = (width as usize * 3).next_multiple_of(4);
        let pixels = row * height as usize;
        let mut out = b"BM".to_vec();
        out.extend((54 + pixels as u32).to_le_bytes());
        out.extend([0; 4]);
        out.extend(54u32.to_le_bytes());
        out.extend(40u32.to_le_bytes());
        out.extend((width as i32).to_le_bytes());
        out.extend((height as i32).to_le_bytes());
        out.extend([1, 0, 24, 0]);
        out.extend([0; 4]);
        out.extend((pixels as u32).to_le_bytes());
        out.extend([0; 16]);
        out.resize(54 + pixels, 0xff);
        out
    }

    /// Mutation check: bound `PictureC::decode` by `Bounds::UNTRUSTED` and
    /// the wide picture is blank.
    #[test]
    fn a_chosen_picture_is_not_held_to_the_bounds_of_an_untrusted_icon() {
        let wide = bmp(MAX_SOURCE_SIDE + 8, 2);
        let dir = std::env::temp_dir().join(format!("icedtea-wide-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("wide.bmp");
        std::fs::write(&path, &wide).expect("write");
        let untrusted = DecodedPicture::from_file(&path);
        let chosen = PictureC::decode(&PictureSource::File(Rc::from(path.as_path())));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(untrusted.is_none(), "an icon this wide is refused");
        assert_eq!(chosen.map(|i| i.width()), Some(MAX_SOURCE_SIDE as i32 + 8));
        // A 24 MP photo, an 8K wallpaper, a 108 MP phone photo.
        for (w, h) in [(6000, 4000), (7680, 4320), (12_000, 9000)] {
            assert!(!source_fits(w, h) && Bounds::CHOSEN.fit(w, h), "{w}x{h}");
        }
        assert!(!Bounds::CHOSEN.fit(65_535, 65_535), "a hostile header");
    }

    /// Mutation check: draw `self.image` itself, whatever the size, or keep
    /// `small` when the size has changed.
    #[test]
    fn a_picture_drawn_small_is_made_of_all_its_pixels() {
        // One white column in four, the rest black: at a quarter of the size
        // the nearest pixel is always black, or always white.
        let rgba: Vec<u8> = (0..64 * 64)
            .flat_map(|at| {
                if at % 4 == 0 {
                    [255; 4]
                } else {
                    [0, 0, 0, 255]
                }
            })
            .collect();
        let picture = DecodedPicture::from_rgba(64, 64, &rgba).expect("decodes");
        for side in [16, 8, 16] {
            let small = picture.0.at(side, side);
            assert_eq!((small.width(), small.height()), (side, side));
            for at in 1..side - 1 {
                let grey = small.read_pixel(at, at).expect("inside");
                assert!((grey.r - 0.25).abs() < 0.08, "{} at {at}", grey.r);
                assert!((grey.a - 1.0).abs() < 0.01);
            }
        }
        assert_eq!(picture.0.at(64, 64).width(), 64, "its own size as it is");
        assert_eq!(picture.0.at(100, 100).width(), 64);

        // What is transparent has no colour to lend.
        let edge: Vec<u8> = (0..4 * 4)
            .flat_map(|at| {
                if at % 4 < 2 {
                    [255, 0, 0, 255]
                } else {
                    [0, 255, 0, 0]
                }
            })
            .collect();
        let picture = DecodedPicture::from_rgba(4, 4, &edge).expect("decodes");
        let small = picture.0.at(2, 2);
        assert!((0..2).all(|x| small.read_pixel(x, 0).expect("inside").g == 0.0));
    }

    #[test]
    fn a_large_image_is_scaled_to_a_bounded_thumbnail() {
        let picture = DecodedPicture::from_rgba(1500, 10, &vec![0x80u8; 1500 * 10 * 4])
            .expect("a large image is kept, scaled");
        assert_eq!((picture.width(), picture.height()), (1024, 7));
        let tall = DecodedPicture::from_rgba(1, 3000, &vec![0x80u8; 3000 * 4]).expect("tall");
        assert_eq!(
            (tall.width(), tall.height()),
            (1, 1024),
            "a side never rounds to 0"
        );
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
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "icedtea-picture-formats-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        for (name, bytes) in [("icon.gif", GIF_1X1), ("icon.webp", WEBP_1X1)] {
            let path = dir.join(name);
            std::fs::write(&path, bytes).expect("write");
            let picture = DecodedPicture::from_file(&path);
            assert_eq!(
                picture.map(|p| (p.width(), p.height())),
                Some((1, 1)),
                "{name} decodes"
            );
            // The widget shows every format an icon may have: a WebP
            // wallpaper previews in Settings.
            let shown = PictureC::decode(&PictureSource::File(Rc::from(path.as_path())));
            assert_eq!(shown.map(|i| i.width()), Some(1), "{name} shows");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_svg_file_renders_at_the_size_asked() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "icedtea-picture-svg-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let svg = dir.join("icon.svg");
        std::fs::write(
            &svg,
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"><rect width="16" height="16" fill="#3070c0"/></svg>"##,
        )
        .expect("write");
        let picture = DecodedPicture::from_svg_file(&svg, 40).expect("an SVG renders");
        assert_eq!((picture.width(), picture.height()), (40, 40));
        // One without a `viewBox` is the size it says it is, larger or smaller
        // than the box, and all of it shows.
        // Mutation check: leave `view_box` unset in `svg_parse_logged`.
        for side in [16.0, 40.0, 128.0] {
            let at = |of: f32| side * of;
            let body = format!(
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="{side}" height="{side}">
                     <rect width="{side}" height="{side}" fill="#c0c0c0"/>
                     <rect x="{0}" y="{0}" width="{1}" height="{1}" fill="#ff0000"/>
                   </svg>"##,
                at(0.25),
                at(0.5),
            );
            std::fs::write(&svg, body).expect("write");
            let picture = DecodedPicture::from_svg_file(&svg, 40).expect("an SVG renders");
            let pixel = |x: i32, y: i32| {
                let pixels = picture.0.image.peek_pixels().expect("a raster image");
                let at = y as usize * picture.0.image.row_bytes() + x as usize * 4;
                [pixels[at], pixels[at + 1], pixels[at + 2], pixels[at + 3]]
            };
            for corner in [(4, 4), (35, 4), (4, 35), (35, 35)] {
                assert_eq!(
                    pixel(corner.0, corner.1),
                    [0xC0, 0xC0, 0xC0, 0xFF],
                    "{side}"
                );
            }
            let red = pixel(20, 20);
            assert_eq!((red[1], red[3]), (0, 0xFF), "the middle of {side}");
        }
        let png_named_svg = dir.join("junk.svg");
        std::fs::write(&png_named_svg, b"not an svg").expect("write");
        assert!(DecodedPicture::from_svg_file(&png_named_svg, 40).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_or_undecodable_file_is_none() {
        assert!(DecodedPicture::from_file(Path::new("/nonexistent/icon.png")).is_none());
        // Unique per run: a PID repeats across container runs, and a FIFO
        // left by an earlier failed run would make `mkfifoat` fail.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir =
            std::env::temp_dir().join(format!("icedtea-picture-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let junk = dir.join("junk.png");
        std::fs::write(&junk, b"not an image").expect("write");
        assert!(DecodedPicture::from_file(&junk).is_none());

        // A FIFO with no writer must not block the caller.
        let fifo = dir.join("fifo.png");
        rustix::fs::mkfifoat(
            rustix::fs::CWD,
            &fifo,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
        )
        .expect("mkfifo");
        assert!(DecodedPicture::from_file(&fifo).is_none());

        // A small file declaring an oversized canvas is refused from its
        // header alone.
        let big = MAX_SOURCE_SIDE + 1;
        let image = skia_rs_safe::codec::Image::from_color(big as i32, 1, 0xff00_00ff)
            .expect("an oversized image");
        let png = {
            use skia_rs_safe::codec::{ImageEncoder as _, PngEncoder};
            PngEncoder::new().encode_bytes(&image).expect("encode")
        };
        let bomb = dir.join("wide.png");
        std::fs::write(&bomb, png).expect("write");
        assert!(DecodedPicture::from_file(&bomb).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn contain_keeps_the_aspect_and_centres() {
        let fit = contain(Rect::new(0.0, 0.0, 20.0, 20.0), 40.0, 20.0);
        assert_eq!(fit, Rect::new(0.0, 5.0, 20.0, 10.0));
        assert!(contain(Rect::new(0.0, 0.0, 20.0, 20.0), 0.0, 20.0).is_empty());
    }
}
