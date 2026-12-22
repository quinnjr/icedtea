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
use crate::icons::{self, IconFormat, IconTheme, Palette};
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

/// The largest file [`DecodedPicture::from_file`] reads, in bytes.
const MAX_PICTURE_FILE: u64 = 8 * 1024 * 1024;

/// A small image from elsewhere (a notification's icon), made ready to draw
/// by [`picture_sized`].
///
/// [`picture`] decodes its file every time its node is built and lays out at
/// the image's own size. This is decoded once, by whoever has the time, and
/// scaled there and then to the pixels it will take on the screen: drawing it
/// is a copy, and nothing larger is kept. `Send + Sync`: make it on a worker
/// thread and hand it to the UI thread.
///
/// Every constructor takes that size, `px`: the longest side of the result.
/// (A smaller image stays as it is, and is drawn larger.)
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
    /// `None` for pixels that are not all there.
    #[must_use]
    pub fn from_pixels(pixels: Pixels, px: u32) -> Option<Self> {
        let pixels = pixels.fit(px)?;
        let info = rgba_info(pixels.width(), pixels.height())?;
        let row = pixels.width() as usize * 4;
        skia_rs_safe::codec::Image::from_raster_data(&info, pixels.rgba(), row).map(DecodedPicture)
    }

    /// `image`, scaled down to `px` if it is larger.
    fn from_image(image: skia_rs_safe::codec::Image, px: u32) -> Option<Self> {
        let width = u32::try_from(image.width()).ok()?;
        let height = u32::try_from(image.height()).ok()?;
        if width.max(height) <= px {
            return Some(DecodedPicture(image));
        }
        let row = width as usize * 4;
        let mut rgba = vec![0; row * height as usize];
        if !image.read_pixels(&rgba_info(width, height)?, &mut rgba, row, 0, 0) {
            return None;
        }
        DecodedPicture::from_pixels(Pixels::new(width, height, rgba)?, px)
    }

    /// An image file another process names: an SVG document by its extension,
    /// else a PNG, JPEG, GIF, WebP, BMP or ICO.
    ///
    /// The path is untrusted, and so is what is there. The open is
    /// non-blocking (a FIFO with no writer, or a device, would otherwise never
    /// return), only a regular file of a few MiB is read, and the size an
    /// image declares is checked before a single pixel is decoded (a small
    /// file can declare a huge canvas). An SVG document is refused unless it
    /// is plain vector work (no embedded image, no reference outside itself)
    /// that costs a bounded amount to draw at `px`; a symbolic one
    /// (`*-symbolic.svg`) is drawn in `palette`'s colours, as one from an
    /// icon theme is.
    ///
    /// A regular file on a stalled filesystem (a hung network or FUSE mount)
    /// can still block the read: call this off the UI thread, with a deadline
    /// the caller enforces.
    #[must_use]
    pub fn from_file(path: &Path, px: u32, palette: &Palette) -> Option<Self> {
        let bytes = read_bounded(path)?;
        let svg = path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("svg"));
        if !svg {
            return DecodedPicture::from_image(decode::decode(&bytes, Bounds::UNTRUSTED)?, px);
        }
        let px = i32::try_from(px.clamp(1, icons::MAX_ICON_PX)).ok()?;
        let text = String::from_utf8_lossy(&bytes);
        if !untrusted_svg::text_fits(&text) {
            return None;
        }
        let recolour = icons::lookup::path_is_symbolic(path).then_some(palette);
        untrusted_svg::tame(icons::svg_parse_logged(path, &text)?, px, recolour)?
            .draw()
            .map(DecodedPicture)
    }

    /// The icon `theme` has for `name`, for a box of `size` logical pixels at
    /// the output's `scale`. `None` if it has none, or one that cannot be
    /// drawn: there is no stand-in, unlike with [`IconTheme::lookup`].
    ///
    /// Reads files, as [`DecodedPicture::from_file`] does.
    #[must_use]
    pub fn from_theme(
        theme: &IconTheme,
        name: &str,
        size: u32,
        scale: u32,
        palette: &Palette,
    ) -> Option<Self> {
        let file = theme.find(name, size, scale)?;
        let px = size * scale;
        if file.format == IconFormat::Png {
            return DecodedPicture::from_file(&file.path, px, palette);
        }
        icons::render::render(&file, size, scale, palette).map(DecodedPicture)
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
        let wide = bmp(decode::MAX_SOURCE_SIDE + 8, 2);
        let dir = std::env::temp_dir().join(format!("icedtea-wide-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("wide.bmp");
        std::fs::write(&path, &wide).expect("write");
        let untrusted = DecodedPicture::from_file(&path, 40, &no_palette());
        let chosen = PictureC::decode(&PictureSource::File(Rc::from(path.as_path())));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(untrusted.is_none(), "an icon this wide is refused");
        assert_eq!(
            chosen.map(|i| i.width()),
            Some(decode::MAX_SOURCE_SIDE as i32 + 8)
        );
        // A 24 MP photo, an 8K wallpaper, a 108 MP phone photo.
        for (w, h) in [(6000, 4000), (7680, 4320), (12_000, 9000)] {
            assert!(
                !Bounds::UNTRUSTED.fit(w, h) && Bounds::CHOSEN.fit(w, h),
                "{w}x{h}"
            );
        }
        assert!(!Bounds::CHOSEN.fit(65_535, 65_535), "a hostile header");
    }

    fn no_palette() -> Palette {
        Palette::for_color(crate::css::value::Rgba::TRANSPARENT)
    }

    /// The colour at `x`, `y`, straight alpha.
    fn colour(picture: &DecodedPicture, x: i32, y: i32) -> [u8; 4] {
        let mut rgba = [0; 4];
        let one = rgba_info(1, 1).expect("small");
        assert!(picture.0.read_pixels(&one, &mut rgba, 4, x, y));
        rgba
    }

    /// Mutation check: have `from_image` keep the image as it is, or draw it
    /// smaller by the nearest pixel.
    #[test]
    fn a_large_file_is_kept_at_the_size_asked_for_and_made_of_all_its_pixels() {
        // One white column in four, the rest black.
        let columns = (0..64 * 48).flat_map(|at| match at % 4 {
            0 => [255; 4],
            _ => [0, 0, 0, 255],
        });
        let image =
            DecodedPicture::from_pixels(Pixels::new(64, 48, columns.collect()).expect("whole"), 64);
        let image = image.expect("as it is");
        assert_eq!((image.width(), image.height()), (64, 48));
        let dir = std::env::temp_dir().join(format!("icedtea-columns-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("columns.png");
        let png = {
            use skia_rs_safe::codec::{ImageEncoder as _, PngEncoder};
            PngEncoder::new().encode_bytes(&image.0).expect("encode")
        };
        std::fs::write(&path, png).expect("write");
        let small = DecodedPicture::from_file(&path, 16, &no_palette());
        let _ = std::fs::remove_dir_all(&dir);
        let small = small.expect("decodes");
        assert_eq!((small.width(), small.height()), (16, 12));
        for x in 0..16 {
            assert_eq!(colour(&small, x, 5), [64, 64, 64, 255]);
        }
    }

    /// Mutation check: have `find` fall back to `image-missing`, or
    /// `from_file` render every document as it is.
    #[test]
    fn a_themes_icon_is_found_or_not_and_a_symbolic_one_is_recoloured() {
        let theme = IconTheme::with_name_and_roots("MiniTheme", icons::test_support::roots());
        let red = Palette::for_color(crate::css::value::Rgba {
            r: 1.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        });
        let get = |name: &str| DecodedPicture::from_theme(&theme, name, 16, 2, &red);
        assert!(get("document-open").is_some_and(|p| p.width() <= 32));
        assert!(get("no-such-icon").is_none());
        assert!(get("../document-open").is_none());
        let file = theme.find("document-open-symbolic", 16, 1).expect("there");
        assert!(file.symbolic);
        let by_path = DecodedPicture::from_file(&file.path, 32, &red).expect("renders");
        let recoloured =
            (0..32 * 32).any(|at| colour(&by_path, at % 32, at / 32) == [255, 0, 0, 255]);
        assert!(recoloured);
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
            let picture = DecodedPicture::from_file(&path, 40, &no_palette());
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
        let picture = DecodedPicture::from_file(&svg, 40, &no_palette()).expect("an SVG renders");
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
            let picture =
                DecodedPicture::from_file(&svg, 40, &no_palette()).expect("an SVG renders");
            let pixel = |x: i32, y: i32| colour(&picture, x, y);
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
        // One sized in percent is as large as the box, and a unit in it is a
        // pixel.
        // Mutation check: give it a `viewBox` too; one of 1x1 shows nothing
        // but the grey, blown up.
        std::fs::write(
            &svg,
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="100%" height="100%">
                 <rect width="40" height="40" fill="#c0c0c0"/>
                 <rect x="10" y="10" width="20" height="20" fill="#ff0000"/>
               </svg>"##,
        )
        .expect("write");
        let picture = DecodedPicture::from_file(&svg, 40, &no_palette()).expect("an SVG renders");
        assert_eq!(colour(&picture, 4, 4), [0xC0, 0xC0, 0xC0, 0xFF]);
        assert_eq!(colour(&picture, 20, 20)[..2], [0xFF, 0]);
        let png_named_svg = dir.join("junk.svg");
        std::fs::write(&png_named_svg, b"not an svg").expect("write");
        assert!(DecodedPicture::from_file(&png_named_svg, 40, &no_palette()).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_or_undecodable_file_is_none() {
        assert!(
            DecodedPicture::from_file(Path::new("/nonexistent/icon.png"), 40, &no_palette())
                .is_none()
        );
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
        assert!(DecodedPicture::from_file(&junk, 40, &no_palette()).is_none());

        // A FIFO with no writer must not block the caller.
        let fifo = dir.join("fifo.png");
        rustix::fs::mkfifoat(
            rustix::fs::CWD,
            &fifo,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
        )
        .expect("mkfifo");
        assert!(DecodedPicture::from_file(&fifo, 40, &no_palette()).is_none());

        // A small file declaring an oversized canvas is refused from its
        // header alone.
        let big = decode::MAX_SOURCE_SIDE + 1;
        let image = skia_rs_safe::codec::Image::from_color(big as i32, 1, 0xff00_00ff)
            .expect("an oversized image");
        let png = {
            use skia_rs_safe::codec::{ImageEncoder as _, PngEncoder};
            PngEncoder::new().encode_bytes(&image).expect("encode")
        };
        let bomb = dir.join("wide.png");
        std::fs::write(&bomb, png).expect("write");
        assert!(DecodedPicture::from_file(&bomb, 40, &no_palette()).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn contain_keeps_the_aspect_and_centres() {
        let fit = contain(Rect::new(0.0, 0.0, 20.0, 20.0), 40.0, 20.0);
        assert_eq!(fit, Rect::new(0.0, 5.0, 20.0, 10.0));
        assert!(contain(Rect::new(0.0, 0.0, 20.0, 20.0), 0.0, 20.0).is_empty());
    }
}
