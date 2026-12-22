//! Icon theming: freedesktop icon-theme lookup, SVG/PNG rasterisation,
//! GTK's symbolic recolouring, and the `gtkcssimagebuiltin` shapes.
//!
//! Three layers, bottom up:
//!
//! 1. [`theme::IconTheme`] resolves `(name, size, scale, symbolic)` to a file
//!    on disk, following the freedesktop Icon Theme Specification's
//!    `FindIcon` exactly — including its "closest size *within this theme*
//!    before the next theme in the chain" rule, which is the part
//!    implementations usually get wrong.
//! 2. [`render::render`] rasterises one such file at a requested pixel size,
//!    recolouring it first when it is symbolic.
//! 3. `crate::paint::icon::paint_icon` reads the `-gtk-icon-*` properties off
//!    a computed style and draws the result into an allocation.
//!
//! Cursor themes are deliberately absent: icedtea supports
//! `wp_cursor_shape_v1`, so the `cursor` property maps to a protocol shape
//! name and no client-side cursor theme is ever loaded.
//!
//! [`builtin::Builtin`] predates the rest of this module (P5 needed its
//! shapes for `CheckButton`/`SpinButton` before P7 landed); P7 has since
//! filled in its real geometry.

pub mod builtin;
pub mod lookup;
pub mod render;
pub mod symbolic;
pub mod theme;

use std::rc::Rc;

use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use skia_rs_safe::svg::{SvgNode, SvgNodeKind};

use crate::decode::{Bounds, codec_may_decode};
use crate::text::markup_attributes;

// This line grows as items land; see the re-export table in Task 1's
// idempotence note. `Builtin` was already re-exported here by P5.
pub use builtin::Builtin;
pub use theme::{
    DirKind, IconEnv, IconFile, IconTheme, Palette, SubDir, ThemeIndex,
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

/// A conservative bound on an SVG *text*'s element nesting and count,
/// computed without parsing it.
///
/// `parse_svg` recurses over the document, so a deeply nested file overflows
/// the stack *inside the parser* — a tree-walking budget applied to the
/// result never gets to run. This scan is therefore the guard that matters,
/// and it is deliberately crude: `<` may not appear unescaped in element
/// content or in an attribute value, so counting angle brackets is a sound
/// over-approximation of the nesting the parser is about to recurse into.
/// Over-approximating costs at worst an `image-missing`, which is what an
/// unrenderable icon draws anyway.
fn text_within_budget(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut elements = 0usize;
    for (index, byte) in bytes.iter().enumerate() {
        if *byte != b'<' {
            continue;
        }
        match bytes.get(index + 1) {
            Some(b'/') => depth = depth.saturating_sub(1),
            // Comments, CDATA sections, doctypes and processing instructions
            // open no element and nest nothing.
            Some(b'!' | b'?') | None => {}
            Some(_) => {
                elements += 1;
                if elements > symbolic::MAX_SVG_NODES {
                    return false;
                }
                // `<g/>` opens and closes in one go; `<g>` does not. Looked
                // for up to the next `<` only, which no tag may hold: were it
                // looked for to the end, a file of `<g<g<g...` would be read
                // through once for every one of them.
                let end = bytes[index + 1..]
                    .iter()
                    .position(|b| matches!(b, b'>' | b'<'))
                    .map(|offset| index + 1 + offset);
                let self_closing =
                    end.is_some_and(|end| bytes[end] == b'>' && bytes[end - 1] == b'/');
                if !self_closing {
                    depth += 1;
                    if depth > symbolic::MAX_SVG_DEPTH {
                        return false;
                    }
                }
            }
        }
    }
    true
}

/// The attributes of the root element's tag in the SVG document `text`.
fn root_attributes(text: &str) -> &str {
    let mut rest = text;
    while let Some((_, tag)) = rest.split_once('<') {
        rest = match tag.strip_prefix("!--") {
            Some(comment) => comment.split_once("-->").map_or("", |(_, after)| after),
            None if tag.starts_with(['!', '?']) => tag,
            None => {
                let mut quote = None;
                let end = tag.find(|c| {
                    match quote {
                        Some(open) if open == c => quote = None,
                        None if matches!(c, '"' | '\'') => quote = Some(c),
                        _ => {}
                    }
                    quote.is_none() && c == '>'
                });
                let tag = &tag[..end.unwrap_or(tag.len())];
                return tag.split_once(char::is_whitespace).map_or("", |(_, a)| a);
            }
        };
    }
    ""
}

/// Whether the SVG document `text` says how large it is: its root has both a
/// `width` and a `height`, and neither is relative to what it is drawn into.
///
/// The parsed document cannot tell: the parser takes a missing one for 100,
/// `100%` for 1 and `100vw` for 1000. (It takes `auto`, and whatever is no
/// length, for 0.)
fn has_own_size(text: &str) -> bool {
    let attributes = root_attributes(text);
    ["width", "height"].iter().all(|side| {
        markup_attributes(attributes)
            .find(|(name, _)| name == side)
            .is_some_and(|(_, length)| {
                let length = length.trim_end();
                !["%", "vw", "vh", "vmin", "vmax"]
                    .iter()
                    .any(|unit| length.ends_with(unit))
            })
    })
}

/// Give `dom`, parsed from `text`, the `viewBox` that scales it from its own
/// size to the box it is drawn into. The renderer scales nothing but a
/// `viewBox`: of a 128 px icon without one, a 16 px box would show the top
/// left corner.
///
/// | `viewBox`                          | `width` and `height`  | drawn                      |
/// |------------------------------------|-----------------------|----------------------------|
/// | four numbers, neither size below 0 | any                   | the `viewBox`, fitted      |
/// | none, or not that                  | both lengths, above 0 | that size, fitted          |
/// | none, or not that                  | any other             | as large as the box, 1:1   |
///
/// (A `viewBox` with a size of 0 is one, and by the SVG specification draws
/// nothing.) An `<svg>` with only one of the two, a percentage or `auto` has
/// no size of its own to scale from: it takes its container's.
fn settle_view_box(dom: &mut skia_rs_safe::svg::SvgDom, text: &str) {
    let given = dom.view_box.take();
    dom.view_box = given.filter(|given| given.width() >= 0.0 && given.height() >= 0.0);
    if dom.view_box.is_none() && dom.width > 0.0 && dom.height > 0.0 && has_own_size(text) {
        dom.view_box = Some(dom.get_view_box());
    }
}

/// Empty every `<image>` whose data [`codec_may_decode`] has something
/// against: the renderer hands it to the codec as it is, whatever size it
/// declares. The rest of the document is drawn without it.
fn drop_oversized_images(root: &mut SvgNode) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if let SvgNodeKind::Image(image) = &mut node.kind {
            let fine =
                image_data(&image.href).is_some_and(|bytes| codec_may_decode(&bytes, Bounds::ICON));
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
/// A document that exceeds [`symbolic::MAX_SVG_DEPTH`]/[`symbolic::MAX_SVG_NODES`]
/// is refused here rather than downstream, because both the *parser* and the
/// *renderer* recurse over the tree — recoloured or not, symbolic or not.
/// Refusing at the parse makes it a miss, so the caller falls through to
/// `image-missing` exactly as it does for a corrupt PNG.
pub(crate) fn svg_parse_logged(
    path: &std::path::Path,
    text: &str,
) -> Option<skia_rs_safe::svg::SvgDom> {
    if !text_within_budget(text) {
        render::log_once(path, "icon SVG exceeds the depth or node budget");
        return None;
    }
    match skia_rs_safe::svg::parse_svg(text) {
        Ok(mut dom) => {
            // The text scan bounds what the parser recursed into; this bounds
            // what it actually produced, which is what the renderer walks.
            if symbolic::measure(&dom.root).is_none() {
                render::log_once(path, "icon SVG exceeds the depth or node budget");
                return None;
            }
            settle_view_box(&mut dom, text);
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
    /// Looked up for spec fidelity, never decoded: `skia-rs-codec` has no
    /// XPM decoder, so [`render::render`] returns `None` for it and the
    /// caller falls through to `image-missing`.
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

/// The extensions the spec searches, in its own order.
pub(crate) const SEARCH_EXTENSIONS: [IconFormat; 3] =
    [IconFormat::Png, IconFormat::Svg, IconFormat::Xpm];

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

    /// What every combination of `viewBox`, `width` and `height` scales from,
    /// `None` for nothing (1:1).
    ///
    /// Mutation check: have `has_own_size` ask for either of the two, take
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
    /// the root's own tag, or end that at a quoted `>`.
    #[test]
    fn only_the_roots_own_size_counts() {
        for yes in [
            "<svg width='1' height='1'/>",
            "<?xml version='1.0'?><!DOCTYPE svg><!-- <svg width='1%'> -->\n<svg a='>' height = '5' width=\"5\">",
        ] {
            assert!(super::has_own_size(yes), "{yes}");
        }
        for no in [
            "<svg><rect width='1' height='1'/></svg>",
            "<svg>width='1' height='1'</svg>",
            "<!-- <svg width='1' height='1'> --><svg width='16'/>",
            "<svg stroke-width='5' height='16'/>",
            "<svg width='1' height='1",
            "<!-- ",
            "",
        ] {
            assert!(!super::has_own_size(no), "{no}");
        }
    }

    /// Mutation check: look for a tag's end past the next `<`. Each of these
    /// then ends in `/>` too, after a scan of all the rest.
    #[test]
    fn a_tag_ends_before_the_next_one_begins() {
        let within = super::text_within_budget;
        let depth = super::symbolic::MAX_SVG_DEPTH;
        assert!(within(&"<g/>".repeat(depth * 2)));
        assert!(within(&"<g a='1' />".repeat(depth * 2)));
        assert!(!within(&"<g>".repeat(depth + 1)));
        assert!(!within(&format!("{}/>", "<g ".repeat(depth * 2))));
    }

    // The spec searches `png`, `svg`, `xpm`, in that order and no other.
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

    // Every parsed document is measured, not only the symbolic ones: the
    // renderer recurses over the tree whichever kind it is, so an
    // over-budget document must never leave the parse at all.
    // Mutation check: drop the `measure` call from `svg_parse_logged` and the
    // deep document parses -- and is then handed to a recursive renderer.
    #[test]
    fn an_over_budget_svg_is_refused_at_the_parse() {
        use super::symbolic::MAX_SVG_DEPTH;

        let depth = MAX_SVG_DEPTH * 4;
        let mut text = String::from("<svg xmlns=\"http://www.w3.org/2000/svg\">");
        for _ in 0..depth {
            text.push_str("<g>");
        }
        text.push_str("<rect width=\"1\" height=\"1\"/>");
        for _ in 0..depth {
            text.push_str("</g>");
        }
        text.push_str("</svg>");

        let path = std::path::Path::new("/t/deep.svg");
        assert!(
            super::svg_parse_logged(path, &text).is_none(),
            "a {depth}-deep document survived the budget"
        );
        // A shallow one still parses, so the budget is not simply refusing
        // everything.
        assert!(
            super::svg_parse_logged(
                path,
                "<svg xmlns=\"http://www.w3.org/2000/svg\"><rect width=\"1\" height=\"1\"/></svg>"
            )
            .is_some()
        );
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
