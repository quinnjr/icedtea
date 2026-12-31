//! Icon theming: freedesktop icon-theme lookup, SVG/PNG rasterisation and
//! GTK's symbolic recolouring.
//!
//! Its own crate so every icedtea process draws icons the same way: the
//! toolkit (`icedtea-ui`, which re-exports this as `icedtea_ui::icons` and
//! adds the CSS-driven palette and GTK's code-drawn shapes) and the
//! compositor, whose server-side title bars are not toolkit windows.
//!
//! Three layers, bottom up:
//!
//! 1. [`theme::IconTheme`] resolves `(name, size, scale, symbolic)` to a file
//!    on disk, following the freedesktop Icon Theme Specification's
//!    `FindIcon` exactly — including its "closest size *within this theme*
//!    before the next theme in the chain" rule, which is the part
//!    implementations usually get wrong.
//! 2. [`render`] rasterises one such file at a requested pixel size, a symbolic
//!    one as a mask ([`Picture`]) that takes any colours. For the user's own
//!    theme a process of its own does this and the lookup ([`helper`]), and
//!    nobody who paints waits for it.
//! 3. The toolkit's `paint::icon::paint_icon` reads the `-gtk-icon-*` properties off
//!    a computed style and draws the result into an allocation.
//!
//! Cursor themes are deliberately absent: icedtea supports
//! `wp_cursor_shape_v1`, so the `cursor` property maps to a protocol shape
//! name and no client-side cursor theme is ever loaded.

mod chosen;
mod color;
pub mod decode;
pub mod desktop;
mod drawn;
pub mod heap;
pub mod helper;
pub mod installed;
pub mod lookup;
mod picture;
pub mod render;
mod resource;
pub mod symbolic;
pub mod theme;

use std::rc::Rc;

use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use skia_rs_safe::core::Rect;
use skia_rs_safe::svg::{SvgNode, SvgNodeKind};

use decode::{Bounds, codec_may_decode};
pub use icedtea_desktop_entry as entry;

pub use chosen::choose_theme;
pub use color::{GRAPHIC_CONTRAST, Rgba};
pub use drawn::{Look, all_drawn};
pub use picture::Picture;
pub use theme::{
    DirKind, IconEnv, IconFile, IconListing, IconTheme, Palette, SubDir, ThemeIndex,
    theme_name_from_settings_ini,
};

/// A rasterised icon, shared by every node that asked for it.
///
/// This is exactly what [`theme::IconTheme::render`] returns and what a
/// widget controller holds on to between frames.
pub type Handle = Rc<skia_rs_safe::codec::Image>;

/// The largest icon this crate will ever rasterise, in device pixels.
///
/// A CSS `-gtk-icon-size: 100000px` is a legal declaration and an
/// `index.theme` may claim `MaxSize=4294967295`; neither may turn into a
/// multi-gigabyte allocation.
pub const MAX_ICON_PX: u32 = 4096;

/// `text` with every `rgb(…)` whose channels are percentages in hex.
///
/// It is how cairo writes a colour, and so every icon that was exported
/// through it, and the parser reads such a colour as black.
fn hex_percent_colours(text: &str) -> std::borrow::Cow<'_, str> {
    let mut out = String::new();
    let mut copied = 0;
    for (start, open) in text.match_indices("rgb(") {
        let args = &text[start + open.len()..];
        let Some(end) = args.find(')') else {
            continue;
        };
        let channels: Option<Vec<u8>> = args[..end]
            .split(',')
            .map(|channel| {
                let percent: f32 = channel.trim().strip_suffix('%')?.trim().parse().ok()?;
                Some((percent.clamp(0.0, 100.0) * 2.55).round() as u8)
            })
            .collect();
        if let Some([r, g, b]) = channels.as_deref() {
            out.push_str(&text[copied..start]);
            out.push_str(&format!("#{r:02x}{g:02x}{b:02x}"));
            copied = start + open.len() + end + 1;
        }
    }
    if copied == 0 {
        return text.into();
    }
    out.push_str(&text[copied..]);
    out.into()
}

/// The `width` and `height` of the root element of the SVG document `text`, as
/// they are written there. The parsed document does not tell whether they are:
/// it has 100 for one that is missing, and 1 for `100%`.
fn root_size(text: &str) -> [Option<&str>; 2] {
    let mut size = [None; 2];
    let mut rest = text;
    // The first tag that is an element's.
    let mut attributes = loop {
        let Some((_, tag)) = rest.split_once('<') else {
            return size;
        };
        rest = match tag.strip_prefix("!--") {
            Some(comment) => comment.split_once("-->").map_or("", |(_, after)| after),
            None if tag.starts_with(['!', '?']) => tag,
            None => break tag,
        };
    };
    // Each up to its value's closing quote; the tag ends where no more come.
    while let Some((name, value)) = attributes.split_once('=') {
        let value = value.trim_start();
        let Some(quote) = value.chars().next().filter(|c| matches!(c, '"' | '\'')) else {
            break;
        };
        let Some((value, after)) = value[1..].split_once(quote) else {
            break;
        };
        if name.contains('>') {
            break;
        }
        match name.split_whitespace().next_back() {
            Some("width") => size[0] = Some(value),
            Some("height") => size[1] = Some(value),
            _ => {}
        }
        attributes = after;
    }
    size
}

/// The view box to draw the document `dom`, parsed from `text`, with: its own,
/// or else the one its size implies.
///
/// An icon is scaled from its own size to the one asked for. The renderer only
/// scales a `viewBox`, and draws a document without one at its own size, so
/// all but the top left corner of a 128 px icon would miss a 16 px box.
///
/// Only a `width` and a `height` that are both there, and neither relative to
/// what it is drawn into, are a size.
///
/// | `viewBox`                          | `width` and `height`  | drawn                      |
/// |------------------------------------|-----------------------|----------------------------|
/// | four numbers, neither size below 0 | any                   | the `viewBox`, fitted      |
/// | none, or not that                  | both lengths, above 0 | that size, fitted          |
/// | none, or not that                  | any other             | as large as the box, 1:1   |
///
/// (A `viewBox` with a size of 0 is one, and by the SVG specification draws
/// nothing.)
fn svg_view_box(text: &str, dom: &skia_rs_safe::svg::SvgDom) -> Option<Rect> {
    let own = |length: Option<&str>| {
        length.is_some_and(|length| {
            let length = length.trim();
            let units = ["px", "pt", "pc", "cm", "mm", "in", "em", "ex"];
            let number = units.iter().find_map(|unit| length.strip_suffix(unit));
            let number = number.unwrap_or(length).parse::<f32>();
            number.is_ok_and(|number| number.is_finite() && number > 0.0)
        })
    };
    let given = |given: &Rect| given.width() >= 0.0 && given.height() >= 0.0;
    dom.view_box.filter(given).or_else(|| {
        let sized = root_size(text).into_iter().all(own);
        (sized && dom.width > 0.0 && dom.height > 0.0)
            .then(|| Rect::from_xywh(0.0, 0.0, dom.width, dom.height))
    })
}

/// Empty every `<image>` whose data [`codec_may_decode`] has something
/// against: the renderer hands it to the codec as it is, whatever size it
/// declares. The rest of the document is drawn without it.
fn drop_oversized_images(root: &mut SvgNode) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if let SvgNodeKind::Image(image) = &mut node.kind {
            let fine = image_data(&image.href)
                .is_some_and(|bytes| codec_may_decode(&bytes, Bounds::CHOSEN));
            if !fine {
                image.href.clear();
            }
        }
        stack.extend(&mut node.children);
    }
}

/// What the renderer makes of an `<image>`'s `href`: the data in a `data:`
/// URI, and nothing for any other.
fn image_data(href: &str) -> Option<Vec<u8>> {
    let (kind, data) = href.strip_prefix("data:")?.split_once(',')?;
    if !kind.contains(";base64") {
        return Some(data.into());
    }
    let digits: Vec<u8> = data
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    BASE64_STANDARD.decode(digits).ok()
}

/// `parse_svg`, with the failure logged once per path.
///
/// Both the parser and the renderer recurse over the document, and `<use>` can
/// make a few lines of it endless: this is for a process that may crash over it
/// ([`helper`]).
pub fn svg_parse_logged(path: &std::path::Path, text: &str) -> Option<skia_rs_safe::svg::SvgDom> {
    match skia_rs_safe::svg::parse_svg(&hex_percent_colours(text)) {
        Ok(mut dom) => {
            dom.view_box = svg_view_box(text, &dom);
            drop_oversized_images(&mut dom.root);
            Some(dom)
        }
        Err(_) => {
            render::log_once(path, "icon SVG could not be parsed");
            None
        }
    }
}

/// GTK 4's `GtkIconSize`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IconSize {
    /// Whatever size the context asks for.
    Inherit,
    /// 16 px, GTK's default menu/button icon size.
    Normal,
    /// 32 px.
    Large,
}

impl IconSize {
    /// The pixel size this asks for, given the size inherited from context.
    #[must_use]
    pub const fn pixels(self, inherited: u32) -> u32 {
        match self {
            IconSize::Inherit => inherited,
            IconSize::Normal => 16,
            IconSize::Large => 32,
        }
    }
}

/// The three file formats the icon-theme spec's search knows about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconFormat {
    /// Scalable vector, the only format symbolic icons come in.
    Svg,
    /// Raster.
    Png,
    /// Named by old desktop entries, never searched for or decoded:
    /// `skia-rs-codec` has no XPM decoder, so it cannot be
    /// drawn.
    Xpm,
}

impl IconFormat {
    /// The format an extension names, ASCII-case-insensitively.
    #[must_use]
    pub fn from_extension(ext: &str) -> Option<IconFormat> {
        if ext.eq_ignore_ascii_case("png") {
            Some(IconFormat::Png)
        } else if ext.eq_ignore_ascii_case("svg") {
            Some(IconFormat::Svg)
        } else if ext.eq_ignore_ascii_case("xpm") {
            Some(IconFormat::Xpm)
        } else {
            None
        }
    }

    /// The lower-case extension for this format.
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            IconFormat::Svg => "svg",
            IconFormat::Png => "png",
            IconFormat::Xpm => "xpm",
        }
    }
}

/// The extensions searched, in the spec's order. The spec's third, `.xpm`, is
/// left out: nothing here decodes it, and finding one would hide a `.png` of
/// the same icon in another directory.
pub(crate) const SEARCH_EXTENSIONS: [IconFormat; 2] = [IconFormat::Png, IconFormat::Svg];

#[cfg(test)]
pub(crate) mod test_support {
    //! Paths into `ui/tests/fixtures/mini-icon-theme/`.
    //!
    //! Every icon test in this crate is hermetic: it reads this fixture and
    //! never `$XDG_DATA_DIRS`, `/usr/share/icons` or the user's home. The one
    //! exception is the Adwaita probe in `ui/tests/icon_theme.rs`, which is
    //! skipped when the theme is not installed.

    use std::path::PathBuf;

    /// The fixture root, resolved from the crate manifest rather than the
    /// process's working directory (which `cargo test` does not pin).
    pub(crate) fn fixture_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mini-icon-theme")
    }

    /// The two themed roots, in search order.
    pub(crate) fn roots() -> Vec<PathBuf> {
        vec![fixture_dir().join("root-a"), fixture_dir().join("root-b")]
    }

    /// The flat, non-themed last resort.
    pub(crate) fn pixmaps() -> Vec<PathBuf> {
        vec![fixture_dir().join("pixmaps")]
    }
}

#[cfg(test)]
mod mod_tests {
    use super::{IconFormat, IconSize};

    // GTK4's `GtkIconSize`: `Inherit` defers to the caller's size, `Normal`
    // is 16 and `Large` is 32.
    // Mutation check: return `inherited` from the `Large` arm and the third
    // assertion fails.
    #[test]
    fn icon_sizes_are_gtk_fours_sixteen_and_thirty_two() {
        assert_eq!(IconSize::Inherit.pixels(24), 24);
        assert_eq!(IconSize::Normal.pixels(24), 16);
        assert_eq!(IconSize::Large.pixels(24), 32);
    }

    // The spec has `png`, `svg` and `xpm`, and no other.
    // Mutation check: make `from_extension` case-sensitive and the
    // `"SVG"` assertion fails.
    #[test]
    fn only_the_three_spec_extensions_are_icon_formats() {
        assert_eq!(IconFormat::from_extension("png"), Some(IconFormat::Png));
        assert_eq!(IconFormat::from_extension("svg"), Some(IconFormat::Svg));
        assert_eq!(IconFormat::from_extension("SVG"), Some(IconFormat::Svg));
        assert_eq!(IconFormat::from_extension("xpm"), Some(IconFormat::Xpm));
        assert_eq!(IconFormat::from_extension("jpeg"), None);
        assert_eq!(IconFormat::from_extension(""), None);
        assert_eq!(IconFormat::Png.extension(), "png");
    }

    // The fixture is checked in, not generated at test time: a test that
    // builds its own PNGs proves the builder, not the lookup. This asserts
    // the shape every later task's tests assume.
    // Mutation check: delete `root-b/MiniTheme/16x16/actions/only-in-root-b.png`
    // and this fails -- which is exactly the file that proves an icon is
    // searched across every root, not only the one holding index.theme.
    #[test]
    fn the_mini_icon_theme_fixture_is_complete() {
        use super::test_support::{fixture_dir, pixmaps, roots};

        let root_a = &roots()[0];
        for relative in [
            "MiniTheme/index.theme",
            "MiniTheme/16x16/actions/document-open.png",
            "MiniTheme/16x16/actions/dual.png",
            "MiniTheme/16x16/actions/broken.png",
            "MiniTheme/scalable/actions/document-open.svg",
            "MiniTheme/symbolic/actions/document-open-symbolic.svg",
            "MiniTheme/symbolic/actions/only-in-symbolic-symbolic.svg",
            "MiniParent/index.theme",
            "MiniParent/24x24/actions/parent-only.png",
            "MiniParent/24x24/actions/dual.png",
            "MiniLoopA/index.theme",
            "MiniLoopB/index.theme",
            "hicolor/index.theme",
            "hicolor/48x48/actions/image-missing.png",
        ] {
            let path = root_a.join(relative);
            assert!(path.is_file(), "missing fixture file {}", path.display());
        }
        assert!(
            roots()[1]
                .join("MiniTheme/16x16/actions/only-in-root-b.png")
                .is_file()
        );
        assert!(pixmaps()[0].join("flat-only.png").is_file());
        assert!(!fixture_dir().join("root-a/MiniTheme/cursors").exists());
    }

    // Mutation check: hand the parser the text as it is and both are black.
    #[test]
    fn a_colour_in_percentages_is_that_colour() {
        let text = r#"<path fill="rgb(100%, 50%,0%)" style="stroke:rgb( 0% , 0%, 100% )"/>"#;
        assert_eq!(
            super::hex_percent_colours(text),
            r##"<path fill="#ff8000" style="stroke:#0000ff"/>"##
        );
        for as_it_is in [
            "rgb(1, 2, 3)",
            "rgb(1%, 2%)",
            "rgb(nan%x)",
            "rgb(1%, 2%, 3%",
            "",
        ] {
            assert_eq!(super::hex_percent_colours(as_it_is), as_it_is);
        }
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8">
            <rect width="8" height="8" fill="rgb(100%, 50%, 0%)"/></svg>"#;
        let dom = super::svg_parse_logged(std::path::Path::new("percent.svg"), svg);
        let source = super::render::Source::Document(Box::new(dom.expect("parsed")));
        let drawn = super::render::draw(&source, 8, false).expect("drawn");
        assert_eq!(drawn.bytes()[..4], [255, 128, 0, 255]);
    }

    /// What every combination of `viewBox`, `width` and `height` scales from,
    /// `None` for nothing (1:1).
    ///
    /// Mutation check: have `svg_view_box` ask for either of the two, take
    /// either missing one for a length, or leave out a unit; keep a `viewBox`
    /// below 0, or drop one of 0.
    #[test]
    fn an_svg_is_scaled_from_its_view_box_or_else_its_own_size() {
        let view_box = |attributes: &str| {
            let text = format!("<svg xmlns='http://www.w3.org/2000/svg' {attributes}/>");
            let dom = super::svg_parse_logged(std::path::Path::new("/t/size.svg"), &text);
            let view_box = dom.unwrap_or_else(|| panic!("{attributes}")).view_box;
            view_box.map(|v| (v.left, v.top, v.width(), v.height()))
        };
        // Neither, one, the other: none of these is a size, whatever the
        // other one says.
        let relative = [
            "", "100%", " 50% ", "0", "-16", "auto", "junk", "100vw", "10vh", "1vmin", "1vmax",
        ];
        let absolute = [
            ("24", 24.0),
            ("24px", 24.0),
            ("18pt", 24.0),
            ("1.5pc", 24.0),
            ("0.25in", 24.0),
            ("2.54cm", 96.0),
            ("25.4mm", 96.0),
            ("2em", 32.0),
            ("2ex", 16.0),
        ];
        let attribute = |name: &str, value: &str| match value {
            "" => String::new(),
            _ => format!("{name}='{value}' "),
        };
        let sized = |w: &str, h: &str| attribute("width", w) + &attribute("height", h);
        for (w, width) in absolute {
            for (h, height) in absolute {
                let (_, _, vw, vh) = view_box(&sized(w, h)).expect("its own size");
                assert!((vw - width).abs() < 0.01 && (vh - height).abs() < 0.01);
            }
            for other in relative {
                assert_eq!(view_box(&sized(w, other)), None, "{w} x {other:?}");
                assert_eq!(view_box(&sized(other, w)), None, "{other:?} x {w}");
            }
        }
        for w in relative {
            for h in relative {
                assert_eq!(view_box(&sized(w, h)), None, "{w:?} x {h:?}");
            }
        }
        // A `viewBox` stands, whatever the size.
        for size in ["", "width='16'", "width='100%' height='auto'"] {
            let given = |v: &str| view_box(&format!("{size} viewBox='{v}'"));
            assert_eq!(given("1 2 32 48"), Some((1.0, 2.0, 32.0, 48.0)));
            assert_eq!(given("0,0,8,8"), Some((0.0, 0.0, 8.0, 8.0)));
            assert_eq!(given("0 0 0 8"), Some((0.0, 0.0, 0.0, 8.0)));
        }
        // One that is none is as good as missing.
        for invalid in ["", "0 0 16", "0 0 -16 16", "none"] {
            let given = |size: &str| view_box(&format!("{size} viewBox='{invalid}'"));
            assert_eq!(given("width='4' height='6'"), Some((0.0, 0.0, 4.0, 6.0)));
            assert_eq!(given("width='4'"), None, "{invalid:?}");
        }
    }

    /// Mutation check: read the attributes of the first `<` there is, or past
    /// the root's own tag.
    #[test]
    fn only_the_roots_own_attributes_are_its_size() {
        for (text, size) in [
            ("<svg width=\"1\" height=\"2%\"/>", [Some("1"), Some("2%")]),
            (
                "<?xml version='1.0'?><!DOCTYPE svg><!-- <svg width='1'> -->\n<svg a='>' height = '5 '>",
                [None, Some("5 ")],
            ),
            (
                "<svg width='16'><rect height='1'/></svg>",
                [Some("16"), None],
            ),
            ("<svg><rect width='1'/></svg>", [None; 2]),
            ("<svg stroke-width='5' height='16'/>", [None, Some("16")]),
            ("<svg width=1>", [None; 2]),
            ("<svg width='1", [None; 2]),
            ("<!-- ", [None; 2]),
            ("", [None; 2]),
        ] {
            assert_eq!(super::root_size(text), size, "{text}");
        }
    }

    // The renderer decodes an embedded image whatever size it declares.
    // Mutation check: drop `drop_oversized_images`, or have it drop them all.
    #[test]
    fn an_svgs_embedded_images_are_kept_unless_they_declare_too_much() {
        use base64::Engine as _;
        use skia_rs_safe::svg::SvgNodeKind;

        let png = |side: u32| {
            let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
            png.extend([side.to_be_bytes(), side.to_be_bytes()].concat());
            png.extend([8, 6, 0, 0, 0, 0, 0, 0, 0]);
            let data = base64::prelude::BASE64_STANDARD.encode(png);
            // With a line break in it, as editors write them.
            format!("data:image/png;base64,\n{}\n{}", &data[..8], &data[8..])
        };
        // A WBMP, a format that has no bounds here: 2 Gi pixels wide.
        let wbmp = "data:image/vnd.wap.wbmp;base64,AACH////fwEAAAAA".to_owned();
        let hrefs = [png(256), png(60_000), wbmp, "file:///x.png".into()];
        let images: String = hrefs
            .iter()
            .map(|href| format!("<g><image width='8' height='8' href='{href}'/></g>"))
            .collect();
        let text = format!("<svg xmlns='http://www.w3.org/2000/svg'>{images}</svg>");
        let path = std::path::Path::new("/t/embedded.svg");
        let dom = super::svg_parse_logged(path, &text).expect("parses");
        let kept = dom.root.children.iter().map(|g| match &g.children[0].kind {
            SvgNodeKind::Image(image) => !image.href.is_empty(),
            other => panic!("{other:?}"),
        });
        assert_eq!(kept.collect::<Vec<_>>(), [true, false, false, false]);
    }

    // The PNGs must really decode, and `broken.png` must really not: two
    // later tasks hang their fallback behaviour off that file.
    // Mutation check: replace `broken.png` with a valid PNG and the last
    // assertion fails.
    #[test]
    fn the_fixture_pngs_decode_and_the_broken_one_does_not() {
        use super::test_support::roots;

        let root_a = &roots()[0];
        let good = std::fs::read(root_a.join("MiniTheme/16x16/actions/document-open.png"))
            .expect("fixture readable");
        let image = skia_rs_safe::codec::decode_image(&good).expect("fixture PNG decodes");
        assert_eq!(image.width(), 16);
        assert_eq!(image.height(), 16);

        let missing = std::fs::read(root_a.join("hicolor/48x48/actions/image-missing.png"))
            .expect("fixture readable");
        let image = skia_rs_safe::codec::decode_image(&missing).expect("fixture PNG decodes");
        assert_eq!(image.width(), 48);

        let broken =
            std::fs::read(root_a.join("MiniTheme/16x16/actions/broken.png")).expect("readable");
        assert!(
            skia_rs_safe::codec::decode_image(&broken).is_err(),
            "broken.png decoded, so the decode-failure fallback has nothing to prove"
        );
    }
}
