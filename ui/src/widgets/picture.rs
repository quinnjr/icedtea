//! `GtkPicture` — `Kind::Picture`, CSS node `picture`.
//!
//! ```text
//! picture
//! ```
//!
//! A picture is a decoded image file, not a themed icon: it goes through
//! [`icedtea_icons::decode`], which checks what a file declares before decoding it. A
//! truncated or hostile file yields `None`, logged once, and the node paints
//! only its box.

use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Once};

use icedtea_contract::Pixels;
use skia_rs_safe::canvas::Canvas;
use skia_rs_safe::paint::Paint;

use crate::css::computed::ComputedStyle;
use crate::css::node::Node;
use crate::icons::decode::{self, Bounds};
use crate::icons::{self, Palette};
use crate::layout::{Allocation, Rect};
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

/// A small image from elsewhere (a notification's icon), made ready to draw
/// by [`picture_sized`].
///
/// [`picture`] decodes its file every time its node is built and lays out at
/// the image's own size. This is scaled once, by whoever has the time, to the
/// pixels it will take on the screen: drawing it is a copy, and nothing larger
/// is kept. `Send + Sync`: make it on a worker thread and hand it to the UI
/// thread.
///
/// It equals its clones. Keep it for as long as it is shown: another one, even
/// of the same pixels, has the surface laid out and painted again. Only a
/// symbolic icon equals any other of the same drawing in the same colours.
#[derive(Clone)]
pub struct DecodedPicture {
    image: Arc<skia_rs_safe::codec::Image>,
    /// What a symbolic icon is drawn from, and in which colours.
    symbolic: Option<Box<(icons::Picture, Palette)>>,
}

const _: fn() = || {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<DecodedPicture>();
};

impl PartialEq for DecodedPicture {
    fn eq(&self, other: &Self) -> bool {
        let is_symbolic = self.symbolic.is_some();
        Arc::ptr_eq(&self.image, &other.image) || is_symbolic && self.symbolic == other.symbolic
    }
}

impl Eq for DecodedPicture {}

impl std::fmt::Debug for DecodedPicture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DecodedPicture({}x{})", self.width(), self.height())
    }
}

impl DecodedPicture {
    /// `pixels` with the longest side at most `px`. (A smaller image stays as
    /// it is, and is drawn larger.) `None` for pixels that are not all there.
    #[must_use]
    pub fn from_pixels(pixels: Pixels, px: u32) -> Option<Self> {
        let pixels = pixels.fit(px)?;
        let info = rgba_info(pixels.width(), pixels.height())?;
        let row = pixels.width() as usize * 4;
        skia_rs_safe::codec::Image::from_raster_data(&info, pixels.rgba(), row).map(|image| {
            DecodedPicture {
                image: Arc::new(image),
                symbolic: None,
            }
        })
    }

    /// An icon that a helper process drew ([`icons::helper`]), in the colours of
    /// `palette` if it is symbolic.
    #[must_use]
    pub fn from_icon(picture: &icons::Picture, palette: &Palette) -> Option<Self> {
        Some(DecodedPicture {
            image: Arc::new(picture.image(palette)?),
            symbolic: picture
                .is_symbolic()
                .then(|| Box::new((picture.clone(), *palette))),
        })
    }

    /// The same, in the colours of `palette` if it is a symbolic icon. Unless it
    /// has them already, that is arithmetic on as many pixels as it has.
    #[must_use]
    pub fn in_colours(&self, palette: &Palette) -> Self {
        let symbolic = self.symbolic.as_deref().filter(|(_, had)| had != palette);
        symbolic
            .and_then(|(picture, _)| Self::from_icon(picture, palette))
            .unwrap_or_else(|| self.clone())
    }

    /// The middle of the image file that `bytes` are, in the shape of `width` x `height` and at
    /// most as large. `None` for what [`decode::decode`] refuses.
    #[must_use]
    pub fn covering(bytes: &[u8], width: u32, height: u32) -> Option<Self> {
        let image = decode::decode(bytes, Bounds::CHOSEN)?;
        let whole = |side: i32| u32::try_from(side).ok().filter(|side| *side > 0);
        let (w, h) = (whole(image.width())?, whole(image.height())?);
        let scale = (f64::from(w) / f64::from(width)).min(f64::from(h) / f64::from(height));
        let of = |side: u32, most: u32| (f64::from(side) * scale).round().clamp(1.0, most.into());
        let (cut_w, cut_h) = (of(width, w) as u32, of(height, h) as u32);
        let (left, top) = ((w - cut_w) / 2, (h - cut_h) / 2);
        let row = cut_w as usize * 4;
        let mut rgba = vec![0; row * cut_h as usize];
        let info = rgba_info(cut_w, cut_h)?;
        let (left, top) = (i32::try_from(left).ok()?, i32::try_from(top).ok()?);
        if !image.read_pixels(&info, &mut rgba, row, left, top) {
            return None;
        }
        // Up to 512 MiB, which is not to be there twice.
        drop(image);
        Self::from_pixels(Pixels::new(cut_w, cut_h, rgba)?, width.max(height))
    }

    #[must_use]
    pub fn width(&self) -> i32 {
        self.image.width()
    }

    #[must_use]
    pub fn height(&self) -> i32 {
        self.image.height()
    }

    /// As large as it fits in `rect`, and in the middle.
    pub(super) fn draw(&self, canvas: &mut Canvas<'_>, rect: Rect) {
        let dest = contain(rect, self.width() as f32, self.height() as f32);
        if !dest.is_empty() {
            canvas.draw_image_rect(&self.image, None, &dest.to_skia(), Some(&Paint::new()));
        }
    }
}

/// Rows of [`Pixels`], as the renderer has it.
fn rgba_info(width: u32, height: u32) -> Option<skia_rs_safe::codec::ImageInfo> {
    use skia_rs_safe::core::{AlphaType, ColorType};
    Some(skia_rs_safe::codec::ImageInfo::new(
        i32::try_from(width).ok()?,
        i32::try_from(height).ok()?,
        ColorType::Rgba8888,
        AlphaType::Unpremul,
    ))
}

/// A `width` x `height` box showing `picture` scaled to fit, aspect kept and
/// centred: never laid out at the image's own size.
#[must_use]
pub fn picture_sized<Msg: Clone + 'static>(
    picture: &DecodedPicture,
    width: i32,
    height: i32,
) -> View<Msg> {
    use crate::widgets::drawing_area::DrawingAreaExt as _;
    View::new(Kind::DrawingArea)
        .prop(PropName::DrawFn, Prop::Picture(picture.clone()))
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
    /// `GtkPicture:can-shrink`: it takes no room for the image, only what is
    /// requested or left over, and draws it into that.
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
    /// Whether the image's size does not matter to the layout.
    pub can_shrink: bool,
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
            can_shrink: matches!(props.get(PropName::Selectable), Some(Prop::Bool(true))),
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
            PropName::Selectable => self.can_shrink = *value == Prop::Bool(true),
            _ => {}
        }
    }

    /// The nodes say all that the pointer does to it.
    fn follows_pointer(&self) -> bool {
        false
    }

    fn on_event(&mut self, _ev: &Event, _cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        Vec::new()
    }

    fn measure(
        &mut self,
        _available: (Option<f32>, Option<f32>),
        _cx: &mut BuildCx<'_>,
    ) -> Option<(f32, f32)> {
        if self.can_shrink {
            return Some((0.0, 0.0));
        }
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
        // One that covers the box is larger than that is.
        let op = skia_rs_safe::canvas::ClipOp::Intersect;
        canvas.save();
        crate::paint::geometry::clip_rounded(canvas, alloc.content_box, &[[0.0; 2]; 4], op);
        canvas.draw_image_rect(image, None, &dest.to_skia(), Some(&Paint::new()));
        canvas.restore();
        true
    }
}

#[cfg(test)]
mod tests {
    /// A picture that is kept is the same one in each view, and another of the same pixels is not:
    /// to compare those would cost as much as to draw them.
    // Mutation checks: no picture equals another; all do; compare only the colours of symbolic
    // ones.
    #[test]
    fn a_picture_equals_what_it_was_cloned_from() {
        use super::{DecodedPicture, picture_sized};
        use crate::view::{PropName, View};
        let pixels = icedtea_contract::Pixels::new(2, 2, vec![255; 16]).expect("all there");
        let of = |pixels: &icedtea_contract::Pixels| DecodedPicture::from_pixels(pixels.clone(), 2);
        let (one, other) = (of(&pixels).expect("one"), of(&pixels).expect("another"));
        assert_eq!(one, one.clone());
        assert_ne!(one, other);
        let drawn = |picture: &DecodedPicture| {
            let view: View<()> = picture_sized(picture, 2, 2);
            view.props.get(PropName::DrawFn).cloned()
        };
        assert!(drawn(&one).is_some());
        assert_eq!(drawn(&one), drawn(&one));
        assert_ne!(drawn(&one), drawn(&other));
    }

    use super::*;

    /// A 1x1 GIF and a 1x1 lossless WebP.
    const GIF_1X1: &[u8] = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\xff\xff\xff\x00\x00\x00!\xf9\x04\x01\x00\x00\x00\x00,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02D\x01\x00;";
    const WEBP_1X1: &[u8] = &[
        0x52, 0x49, 0x46, 0x46, 0x1a, 0x00, 0x00, 0x00, 0x57, 0x45, 0x42, 0x50, 0x56, 0x50, 0x38,
        0x4c, 0x0d, 0x00, 0x00, 0x00, 0x2f, 0x00, 0x00, 0x00, 0x10, 0x07, 0x10, 0x11, 0x11, 0x88,
        0x88, 0xfe, 0x07, 0x00,
    ];

    #[test]
    fn gif_and_webp_files_decode() {
        for (name, bytes) in [("icon.gif", GIF_1X1), ("icon.webp", WEBP_1X1)] {
            // The widget shows every format an icon may have: a WebP
            // wallpaper previews in Settings.
            let shown = PictureC::decode(&PictureSource::Bytes(Rc::from(bytes)));
            assert_eq!(shown.map(|i| i.width()), Some(1), "{name} shows");
        }
    }

    /// It is the middle that is left of an image of another shape, and it is not made larger.
    // Mutation checks: start at the corner; take the larger scale; do not make it smaller.
    #[test]
    fn a_picture_that_covers_a_box_is_cut_to_it() {
        // A BMP, from its lowest row up, of red with a blue middle.
        let bmp = |width: u32, height: u32, is_blue: fn(u32, u32) -> bool| {
            let row = (width * 3).next_multiple_of(4);
            let mut bmp = b"BM".to_vec();
            bmp.extend((54 + row * height).to_le_bytes());
            bmp.extend([0, 0, 0, 0, 54, 0, 0, 0, 40, 0, 0, 0]);
            bmp.extend(width.to_le_bytes());
            bmp.extend(height.to_le_bytes());
            bmp.extend([1, 0, 24, 0]);
            bmp.resize(54, 0);
            for y in 0..height {
                let start = bmp.len();
                for x in 0..width {
                    bmp.extend(if is_blue(x, y) {
                        [255, 0, 0]
                    } else {
                        [0, 0, 255]
                    });
                }
                bmp.resize(start + row as usize, 0);
            }
            bmp
        };
        let wide = bmp(400, 100, |x, _| (150..250).contains(&x));
        let high = bmp(100, 400, |_, y| (150..250).contains(&y));
        for bytes in [wide, high] {
            let cut = DecodedPicture::covering(&bytes, 50, 50).expect("an image");
            assert_eq!((cut.width(), cut.height()), (50, 50));
            for (x, y) in [(1, 1), (48, 1), (1, 48), (48, 48), (25, 25)] {
                let pixel = cut.image.read_pixel(x, y).expect("a pixel");
                assert!(pixel.b > 0.9 && pixel.r < 0.1, "{x} {y}: {pixel:?}");
            }
            let cut = DecodedPicture::covering(&bytes, 400, 200).expect("an image");
            assert!(cut.width() <= 400 && cut.height() <= 200);
            assert_eq!(cut.width(), cut.height() * 2);
        }
        assert!(DecodedPicture::covering(b"no image", 50, 50).is_none());
    }

    #[test]
    fn contain_keeps_the_aspect_and_centres() {
        let fit = contain(Rect::new(0.0, 0.0, 20.0, 20.0), 40.0, 20.0);
        assert_eq!(fit, Rect::new(0.0, 5.0, 20.0, 10.0));
        assert!(contain(Rect::new(0.0, 0.0, 20.0, 20.0), 0.0, 20.0).is_empty());
    }
}
