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
//! 2. [`render::render`] rasterises one such file at a requested pixel size,
//!    recolouring it first when it is symbolic.
//! 3. The toolkit's `paint::icon::paint_icon` reads the `-gtk-icon-*` properties off
//!    a computed style and draws the result into an allocation.
//!
//! Cursor themes are deliberately absent: icedtea supports
//! `wp_cursor_shape_v1`, so the `cursor` property maps to a protocol shape
//! name and no client-side cursor theme is ever loaded.

mod color;
pub mod desktop;
pub mod lookup;
pub mod render;
pub mod symbolic;
pub mod theme;

use std::rc::Rc;

pub use icedtea_desktop_entry as entry;

pub use color::Rgba;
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
                // `<g/>` opens and closes in one go; `<g>` does not.
                let end = bytes[index..].iter().position(|b| *b == b'>');
                let self_closing = end.is_some_and(|offset| bytes[index + offset - 1] == b'/');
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
            break;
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
/// Only a `width` and a `height` that are both there, in absolute units, are a
/// size. Without them the document is as large as the box, which is what the
/// renderer makes of one without a view box.
fn svg_view_box(text: &str, dom: &skia_rs_safe::svg::SvgDom) -> Option<skia_rs_safe::core::Rect> {
    let absolute = |length: Option<&str>| {
        length.is_some_and(|length| {
            let length = length.trim();
            let units = ["px", "pt", "pc", "cm", "mm", "in"];
            let number = units.iter().find_map(|unit| length.strip_suffix(unit));
            number.unwrap_or(length).parse().is_ok_and(f32::is_finite)
        })
    };
    dom.view_box.or_else(|| {
        let sized = root_size(text).into_iter().all(absolute);
        (sized && dom.width > 0.0 && dom.height > 0.0).then(|| dom.get_view_box())
    })
}

/// `parse_svg`, with the failure logged once per path.
///
/// A document that exceeds [`symbolic::MAX_SVG_DEPTH`]/[`symbolic::MAX_SVG_NODES`]
/// is refused here rather than downstream, because both the *parser* and the
/// *renderer* recurse over the tree — recoloured or not, symbolic or not.
/// Refusing at the parse makes it a miss, so the caller falls through to
/// `image-missing` exactly as it does for a corrupt PNG.
pub fn svg_parse_logged(path: &std::path::Path, text: &str) -> Option<skia_rs_safe::svg::SvgDom> {
    if !text_within_budget(text) {
        render::log_once(path, "icon SVG exceeds the depth or node budget");
        return None;
    }
    match skia_rs_safe::svg::parse_svg(&hex_percent_colours(text)) {
        Ok(mut dom) => {
            // The text scan bounds what the parser recursed into; this bounds
            // what it actually produced, which is what the renderer walks.
            if symbolic::measure(&dom.root).is_none() {
                render::log_once(path, "icon SVG exceeds the depth or node budget");
                return None;
            }
            dom.view_box = svg_view_box(text, &dom);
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
    /// `skia-rs-codec` has no XPM decoder, so [`render::render`] returns
    /// `None` for it.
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
        let palette = super::Palette::for_color(super::Rgba {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        });
        let image = super::render::render_dom(&dom.expect("parsed"), 8, false, &palette);
        let pixels = super::render::premultiplied_rgba(&image.expect("rendered"));
        assert_eq!(pixels.expect("pixels")[..4], [255, 128, 0, 255]);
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
