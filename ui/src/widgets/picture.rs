//! `GtkPicture` — `Kind::Picture`, CSS node `picture`.
//!
//! ```text
//! picture
//! ```
//!
//! A picture is a decoded image file, not a themed icon: it goes through
//! `skia_rs_safe::codec` directly. Decoding is untrusted input — a truncated or
//! hostile file yields `None`, logged once, and the node paints only its box.

use std::path::Path;
use std::rc::Rc;
use std::sync::Once;

use skia_rs_safe::canvas::Canvas;
use skia_rs_safe::paint::Paint;

use crate::css::computed::ComputedStyle;
use crate::css::node::Node;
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

/// The largest side a [`DecodedPicture`] accepts, in pixels. Its pixels often
/// come from another process (a notification's `image-data`, an icon file
/// it names), so the size is bounded before anything is allocated.
pub const MAX_DECODED_SIDE: u32 = 1024;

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
pub struct DecodedPicture(std::sync::Arc<skia_rs_safe::codec::Image>);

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
    /// Tightly packed 8-bit RGBA rows with straight (not premultiplied)
    /// alpha. `None` for an empty or oversized image, or too few bytes.
    #[must_use]
    pub fn from_rgba(width: u32, height: u32, rgba: &[u8]) -> Option<Self> {
        use skia_rs_safe::codec::ImageInfo;
        use skia_rs_safe::core::{AlphaType, ColorType};
        if width == 0 || height == 0 || width > MAX_DECODED_SIDE || height > MAX_DECODED_SIDE {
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
        skia_rs_safe::codec::Image::from_raster_data(&info, pixels, row)
            .map(|image| DecodedPicture(std::sync::Arc::new(image)))
    }

    /// An encoded image file. `None` for a file that is missing, not a
    /// regular file, larger than a few MiB, undecodable, or that declares an
    /// oversized image.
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
        let side_ok =
            |side: i32| u32::try_from(side).is_ok_and(|side| side > 0 && side <= MAX_DECODED_SIDE);
        let (width, height) = skia_rs_safe::codec::get_image_dimensions(&bytes).ok()?;
        if !side_ok(width) || !side_ok(height) {
            return None;
        }
        let image = skia_rs_safe::codec::decode_image(&bytes).ok()?;
        if !side_ok(image.width()) || !side_ok(image.height()) {
            return None;
        }
        Some(DecodedPicture(std::sync::Arc::new(image)))
    }

    #[must_use]
    pub fn width(&self) -> i32 {
        self.0.width()
    }

    #[must_use]
    pub fn height(&self) -> i32 {
        self.0.height()
    }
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
    let image = picture.0.clone();
    drawing_area(
        move |canvas: &mut Canvas<'_>, rect: Rect, _cx: &mut PaintCx<'_>| {
            let dest = contain(rect, image.width() as f32, image.height() as f32);
            if !dest.is_empty() {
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
        match skia_rs_safe::codec::decode_image(&bytes) {
            Ok(image) => Some(Rc::new(image)),
            Err(_) => {
                DECODE_WARNED.call_once(|| {
                    tracing::warn!("a picture source could not be decoded; nothing is drawn");
                });
                None
            }
        }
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
        let side = MAX_DECODED_SIDE + 1;
        assert!(
            DecodedPicture::from_rgba(side, 1, &vec![0u8; side as usize * 4]).is_none(),
            "oversized"
        );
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
        let big = MAX_DECODED_SIDE + 1;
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
