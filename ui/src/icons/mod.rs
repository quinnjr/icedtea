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

/// Whether the root element of the SVG document `text` has a percentage for
/// its `width` or `height`, which the parsed document no longer tells.
fn sized_in_percent(text: &str) -> bool {
    let mut rest = text;
    // The first tag that is an element's.
    let mut attributes = loop {
        let Some((_, tag)) = rest.split_once('<') else {
            return false;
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
            return false;
        };
        let Some((value, after)) = value[1..].split_once(quote) else {
            return false;
        };
        if name.contains('>') {
            return false;
        }
        let name = name.split_whitespace().next_back();
        if matches!(name, Some("width" | "height")) && value.trim_end().ends_with('%') {
            return true;
        }
        attributes = after;
    }
    false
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
            // An icon is scaled from its own size to the one asked for. The
            // renderer only scales a `viewBox`, and draws a document without
            // one at its own size, so all but the top left corner of a 128 px
            // icon would miss a 16 px box. One sized in percent has no size of
            // its own (the parser gives `100%` as 1): it is as large as the
            // box, which is what the renderer makes of it without our help.
            if dom.view_box.is_none()
                && dom.width > 0.0
                && dom.height > 0.0
                && !sized_in_percent(text)
            {
                dom.view_box = Some(dom.get_view_box());
            }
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

    /// Mutation check: read the attributes of the first `<` there is, or past
    /// the root's own tag.
    #[test]
    fn only_the_roots_own_size_counts_as_one_in_percent() {
        let percent = super::sized_in_percent;
        for yes in [
            "<svg width=\"100%\" height=\"100%\"/>",
            "<?xml version='1.0'?><!DOCTYPE svg><!-- <svg width='1'> -->\n<svg a='>' height = '50% '>",
        ] {
            assert!(percent(yes), "{yes}");
        }
        for no in [
            "<svg width='16' height='16'><rect width='100%'/></svg>",
            "<svg><rect width='100%'/></svg>",
            "<!-- <svg width='100%'> --><svg width='16'/>",
            "<svg stroke-width='5%' width='16'/>",
            "<svg width=100%>",
            "<svg width='100%",
            "<!-- ",
            "",
        ] {
            assert!(!percent(no), "{no}");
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
