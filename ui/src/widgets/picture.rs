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

use icedtea_contract::Pixels;
use skia_rs_safe::canvas::Canvas;
use skia_rs_safe::paint::Paint;

use crate::css::computed::ComputedStyle;
use crate::css::node::Node;
use crate::decode::{self, Bounds};
use crate::icons::{self, IconTheme, Palette};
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

/// The largest file [`draw_file`] reads, in bytes.
const MAX_PICTURE_FILE: u64 = 8 * 1024 * 1024;

/// A small image from elsewhere (a notification's icon), made ready to draw
/// by [`picture_sized`].
///
/// [`picture`] decodes its file every time its node is built and lays out at
/// the image's own size. This is scaled once, by whoever has the time, to the
/// pixels it will take on the screen: drawing it is a copy, and nothing larger
/// is kept. `Send + Sync`: make it on a worker thread and hand it to the UI
/// thread.
#[derive(Clone)]
pub struct DecodedPicture(skia_rs_safe::codec::Image);

const _: fn() = || {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<DecodedPicture>();
};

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
        skia_rs_safe::codec::Image::from_raster_data(&info, pixels.rgba(), row).map(DecodedPicture)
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

/// An image file, whole and centred in a box of `px` x `px`: an SVG document
/// by its extension or by what it starts with (a symbolic one in `palette`'s
/// colours), else a PNG, JPEG, GIF, WebP, BMP or ICO.
///
/// This is for a file that another program names, and so is made for a
/// process that decodes this one image and ends (the shell's
/// `notif_icons`). A file can make a decoder take any amount of time or
/// memory, or crash; the open and the read can hang, on a mount that does not
/// answer. Limits on the process are what stops all of that. What is checked
/// here is only what is cheaper refused at once: whatever is not a regular
/// file, or is larger than a few MiB, and an image that declares too large a
/// size.
#[must_use]
pub fn draw_file(path: &Path, px: u32, palette: &Palette) -> Option<Pixels> {
    let px = px.clamp(1, icons::MAX_ICON_PX);
    let bytes = read_bounded(path)?;
    let svg = path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("svg"));
    if !svg && !is_svg(&bytes) {
        return draw_boxed(decode::decode(&bytes, Bounds::CHOSEN)?, px);
    }
    let dom = icons::svg_parse_logged(path, &String::from_utf8_lossy(&bytes))?;
    let symbolic = icons::lookup::path_is_symbolic(path);
    let image = icons::render::render_dom(&dom, i32::try_from(px).ok()?, symbolic, palette)?;
    pixels_of(&image)
}

/// Whether `bytes`, of a file whose name does not say, are an SVG document:
/// XML with an `<svg>` in it. (No format of [`decode`]'s starts with a `<`.)
fn is_svg(bytes: &[u8]) -> bool {
    let text = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    text.trim_ascii_start().starts_with(b"<") && text.windows(4).any(|tag| tag == b"<svg")
}

/// The icon `theme` has for `name`, for a box of `size` logical pixels at the
/// output's `scale`, as [`draw_file`] draws it. `None` if it has none, or one
/// that cannot be drawn: there is no stand-in, unlike with
/// [`IconTheme::lookup`].
#[must_use]
pub fn draw_icon(
    theme: &IconTheme,
    name: &str,
    size: u32,
    scale: u32,
    palette: &Palette,
) -> Option<Pixels> {
    let file = theme.find(name, size, scale)?;
    draw_file(&file.path, size.saturating_mul(scale), palette)
}

/// `image` scaled to fit a box of `px` x `px`.
fn draw_boxed(image: skia_rs_safe::codec::Image, px: u32) -> Option<Pixels> {
    // Scaled down by averaging, which drawing it smaller would not do.
    let largest = u32::try_from(image.width().max(image.height())).ok()?;
    let image = if largest > px {
        let pixels = pixels_of(&image)?;
        drop(image);
        DecodedPicture::from_pixels(pixels, px)?.0
    } else {
        image
    };
    let side = i32::try_from(px).ok()?;
    let mut surface = skia_rs_safe::canvas::Surface::new_raster_n32_premul(side, side)?;
    {
        let mut canvas = surface.canvas();
        canvas.clear(skia_rs_safe::core::Color::TRANSPARENT);
        let whole = Rect::new(0.0, 0.0, px as f32, px as f32);
        let dest = contain(whole, image.width() as f32, image.height() as f32);
        canvas.draw_image_rect(&image, None, &dest.to_skia(), Some(&Paint::new()));
    }
    pixels_of(&surface.make_image_snapshot()?)
}

/// The pixels of `image`, all of them.
fn pixels_of(image: &skia_rs_safe::codec::Image) -> Option<Pixels> {
    let width = u32::try_from(image.width()).ok()?;
    let height = u32::try_from(image.height()).ok()?;
    let row = width as usize * 4;
    let mut rgba = vec![0; row * height as usize];
    if !image.read_pixels(&rgba_info(width, height)?, &mut rgba, row, 0, 0) {
        return None;
    }
    Pixels::new(width, height, rgba)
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

/// The bytes of a regular file of at most [`MAX_PICTURE_FILE`].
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
    if !file.metadata().is_ok_and(|meta| meta.is_file()) {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_PICTURE_FILE + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MAX_PICTURE_FILE).then_some(bytes)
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
                canvas.draw_image_rect(&picture.0, None, &dest.to_skia(), Some(&Paint::new()));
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

    fn no_palette() -> Palette {
        Palette::for_color(crate::css::value::Rgba::TRANSPARENT)
    }

    /// The file `name` holding `bytes`, drawn into 40x40, and the directory it
    /// is in.
    fn drawn(name: &str, bytes: &[u8]) -> Option<Pixels> {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).expect("write");
        draw_file(&path, 40, &no_palette())
    }

    fn png(pixels: Pixels) -> Vec<u8> {
        use skia_rs_safe::codec::{ImageEncoder as _, PngEncoder};
        let side = pixels.width().max(pixels.height());
        let image = DecodedPicture::from_pixels(pixels, side).expect("whole");
        PngEncoder::new().encode_bytes(&image.0).expect("encode")
    }

    /// The colour at `x`, `y`, straight alpha.
    fn colour(pixels: &Pixels, x: u32, y: u32) -> [u8; 4] {
        let at = ((y * pixels.width() + x) * 4) as usize;
        pixels.rgba()[at..at + 4].try_into().expect("four bytes")
    }

    /// Mutation check: draw the image smaller without averaging, or at the top
    /// left, or stretch it.
    #[test]
    fn a_file_is_drawn_whole_and_centred_in_its_box() {
        // One white column in four, the rest black.
        let columns = (0..160 * 80).flat_map(|at| match at % 4 {
            0 => [255; 4],
            _ => [0, 0, 0, 255],
        });
        let wide = png(Pixels::new(160, 80, columns.collect()).expect("whole"));
        let small = png(Pixels::new(1, 2, [[9, 8, 7, 255]; 2].concat()).expect("whole"));
        let wide = drawn("wide.png", &wide).expect("draws");
        let small = drawn("small.png", &small).expect("draws");
        for at in 0..40 {
            assert_eq!(colour(&wide, at, 9), [0; 4]);
            assert_eq!(colour(&wide, at, 10), [64, 64, 64, 255]);
            assert_eq!(colour(&wide, at, 29), [64, 64, 64, 255]);
            assert_eq!(colour(&wide, at, 30), [0; 4]);
            assert_eq!(colour(&small, 9, at), [0; 4]);
            assert_eq!(colour(&small, 10, at), [9, 8, 7, 255]);
            assert_eq!(colour(&small, 29, at), [9, 8, 7, 255]);
            assert_eq!(colour(&small, 30, at), [0; 4]);
        }
    }

    /// Mutation check: have `find` fall back to `image-missing`, or
    /// `draw_file` render every document as it is.
    #[test]
    fn a_themes_icon_is_found_or_not_and_a_symbolic_one_is_recoloured() {
        let theme = IconTheme::with_name_and_roots("MiniTheme", icons::test_support::roots());
        let red = Palette::for_color(crate::css::value::Rgba {
            r: 1.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        });
        let get = |name: &str| draw_icon(&theme, name, 16, 2, &red);
        assert!(get("document-open").is_some_and(|p| p.width() == 32));
        assert!(get("no-such-icon").is_none());
        assert!(get("../document-open").is_none());
        let symbolic = get("document-open-symbolic").expect("draws");
        assert!((0..32 * 32).any(|at| colour(&symbolic, at % 32, at / 32) == [255, 0, 0, 255]));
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
        for (name, bytes) in [("icon.gif", GIF_1X1), ("icon.webp", WEBP_1X1)] {
            assert!(drawn(name, bytes).is_some(), "{name} decodes");
            // The widget shows every format an icon may have: a WebP
            // wallpaper previews in Settings.
            let shown = PictureC::decode(&PictureSource::Bytes(Rc::from(bytes)));
            assert_eq!(shown.map(|i| i.width()), Some(1), "{name} shows");
        }
    }

    /// Mutation check: leave `view_box` unset in `settle_view_box`, or take a
    /// missing side for 100 px.
    #[test]
    fn an_svg_fills_the_box_from_its_own_size_or_the_boxs() {
        // `side` units, with a red middle.
        let document = |size: &str, side: f32| {
            format!(
                r##"<svg xmlns="http://www.w3.org/2000/svg" {size}>
                     <rect width="{side}" height="{side}" fill="#c0c0c0"/>
                     <rect x="{0}" y="{0}" width="{1}" height="{1}" fill="#ff0000"/>
                   </svg>"##,
                side * 0.25,
                side * 0.5,
            )
        };
        let sized = |side: f32| format!(r#"width="{side}" height="{side}""#);
        for (size, side) in [
            (sized(16.0), 16.0),
            (sized(40.0), 40.0),
            (sized(128.0), 128.0),
            (r#"viewBox="0 0 16 16""#.into(), 16.0),
            (r#"viewBox="0 0 16 16" width="128""#.into(), 16.0),
            // As large as the box: a unit is a pixel.
            (String::new(), 40.0),
            (r#"width="16""#.into(), 40.0),
            (r#"height="16""#.into(), 40.0),
            (r#"width="100%" height="100%""#.into(), 40.0),
        ] {
            let svg = drawn("icon.svg", document(&size, side).as_bytes()).expect("draws");
            for corner in [(4, 4), (35, 4), (4, 35), (35, 35)] {
                let grey = colour(&svg, corner.0, corner.1);
                assert_eq!(grey, [0xC0, 0xC0, 0xC0, 0xFF], "{size}");
            }
            assert_eq!(colour(&svg, 20, 20), [0xFF, 0, 0, 0xFF], "{size}");
        }
    }

    /// Mutation check: go by the extension alone, or take any XML for one.
    #[test]
    fn an_svg_needs_no_extension() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1 1">
                        <rect width="1" height="1" fill="#ff0000"/></svg>"##;
        for start in [
            "",
            "\u{feff}",
            "\n ",
            "<?xml version='1.0'?>\n<!-- icon -->",
        ] {
            for name in ["app-icon-Xa91", "icon.tmp"] {
                let image = drawn(name, format!("{start}{svg}").as_bytes()).expect("draws");
                assert_eq!(colour(&image, 20, 20), [0xFF, 0, 0, 0xFF], "{start:?}");
            }
        }
        for other in ["<html>an svg</html>", "about <svg>", "<", ""] {
            assert!(!is_svg(other.as_bytes()), "{other:?}");
        }
    }

    /// Mutation check: leave out either check of `is_file`, or the size limit.
    #[test]
    fn a_missing_or_undecodable_file_is_none() {
        let none = |path: &Path| draw_file(path, 40, &no_palette()).is_none();
        assert!(none(Path::new("/nonexistent/icon.png")));
        assert!(none(Path::new("/dev/zero")));
        assert!(drawn("junk.png", b"not an image").is_none());
        assert!(drawn("junk.svg", b"not an svg").is_none());
        let dir = tempfile::tempdir().expect("temp dir");
        // A FIFO with no writer must not block the caller.
        let fifo = dir.path().join("fifo.png");
        let mode = rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR;
        rustix::fs::mkfifoat(rustix::fs::CWD, &fifo, mode).expect("mkfifo");
        assert!(none(&fifo));
        // A good image, but for its size.
        let mut large = png(Pixels::new(1, 1, vec![255; 4]).expect("whole"));
        assert!(drawn("large.png", &large).is_some());
        large.resize(MAX_PICTURE_FILE as usize + 1, 0);
        assert!(drawn("large.png", &large).is_none());
    }

    #[test]
    fn contain_keeps_the_aspect_and_centres() {
        let fit = contain(Rect::new(0.0, 0.0, 20.0, 20.0), 40.0, 20.0);
        assert_eq!(fit, Rect::new(0.0, 5.0, 20.0, 10.0));
        assert!(contain(Rect::new(0.0, 0.0, 20.0, 20.0), 0.0, 20.0).is_empty());
    }
}
