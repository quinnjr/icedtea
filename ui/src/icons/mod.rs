//! Icon theming for the toolkit.
//!
//! The engine (freedesktop lookup, SVG/PNG rasterisation, symbolic
//! recolouring) is the `icedtea-icons` crate, re-exported here whole so
//! `icedtea_ui::icons::*` paths keep working. Two pieces are the toolkit's
//! own: [`builtin`], GTK's code-drawn check/radio/expander shapes, and
//! [`PaletteFromStyle`], which reads an icon's palette off a computed CSS
//! style.

pub mod builtin;

pub use builtin::Builtin;
pub use icedtea_icons::*;

use crate::css::computed::ComputedStyle;
use crate::css::registry::Prop;
use crate::css::value::{ColorCtx, ColorTable, ColorValue, Value};

/// [`Palette`] from a computed style: the toolkit's half of the palette,
/// kept here because it reads CSS, which the icon engine knows nothing of.
pub trait PaletteFromStyle {
    /// `foreground` = the painting node's computed `color`; the other three
    /// come from `-gtk-icon-palette` on that node, falling back to the
    /// theme's `@success_color`/`@warning_color`/`@error_color`.
    ///
    /// `-gtk-icon-palette`'s entries may still carry `@name`s and
    /// `currentColor` here: `computed`'s resolution of the whole value fails
    /// as a unit if *any* entry's `@name` is unknown (`computed.rs:901-907`),
    /// so a sheet with two of the three colours defined leaves the property
    /// unresolved. Resolving per entry here is what makes the two that *are*
    /// defined still count.
    ///
    /// A slot name GTK does not know (anything but `success`, `warning`,
    /// `error`) is ignored: the property is a list of overrides, not a
    /// replacement.
    fn from_style(style: &ComputedStyle, colors: &ColorTable) -> Palette {
        let foreground = style.color();
        let mut palette = Palette::for_color(foreground);
        let Value::IconPalette(entries) = style.raw(Prop::GtkIconPalette) else {
            return palette;
        };
        let ctx = ColorCtx {
            table: colors,
            current: foreground,
            depth: 0,
        };
        for (name, value) in entries.iter() {
            let Some(resolved) = ColorValue::resolve(value, &ctx) else {
                continue;
            };
            if name.eq_ignore_ascii_case("success") {
                palette.success = resolved;
            } else if name.eq_ignore_ascii_case("warning") {
                palette.warning = resolved;
            } else if name.eq_ignore_ascii_case("error") {
                palette.error = resolved;
            }
        }
        palette
    }
}

impl PaletteFromStyle for Palette {}

#[cfg(test)]
pub(crate) mod test_support {
    //! Paths into the icon engine's `icons/tests/fixtures/mini-icon-theme/`,
    //! shared with this crate's icon tests so both read one hermetic theme.

    use std::path::PathBuf;

    /// The fixture root, resolved from this crate's manifest.
    pub(crate) fn fixture_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../icons/tests/fixtures/mini-icon-theme")
    }

    /// The two themed roots, in search order.
    pub(crate) fn roots() -> Vec<PathBuf> {
        vec![fixture_dir().join("root-a"), fixture_dir().join("root-b")]
    }
}

#[cfg(test)]
mod palette_tests {
    use super::{Palette, PaletteFromStyle};
    use crate::css::cascade::CompiledSheet;
    use crate::css::computed::{ComputedStyle, ResolveEnv};
    use crate::css::node::Node;
    use crate::css::select::MatchCx;
    use crate::css::value::Rgba;

    fn palette_for(css: &str) -> Palette {
        let sheet = CompiledSheet::compile(css);
        let node = Node::new("image");
        let env = ResolveEnv::default();
        let mut cx = MatchCx::new();
        let style = ComputedStyle::resolve_chain(&sheet, &node, &env, &mut cx);
        Palette::from_style(&style, &sheet.colors)
    }

    fn hex(color: Rgba) -> u32 {
        color.to_color32().0
    }

    // The foreground slot is the node's own `color`, which is what GTK
    // passes as `colors[0]` to `snapshot_symbolic`.
    // Mutation check: read `Prop::BackgroundColor` instead of `color()` and
    // the first assertion fails.
    #[test]
    fn the_foreground_slot_is_the_nodes_color() {
        let palette = palette_for("image { color: #3584e4 }");
        assert_eq!(hex(palette.foreground), 0xFF35_84E4);
    }

    // With no `@define-color`s in the sheet, the registry's initial
    // `-gtk-icon-palette` (`success @success_color, ...`) cannot resolve, so
    // the slots take the vendored Adwaita values.
    // Mutation check: return `Rgba::TRANSPARENT` for an unresolvable slot and
    // every symbolic status icon paints as nothing.
    #[test]
    fn unresolvable_slots_take_the_vendored_adwaita_defaults() {
        let palette = palette_for("image { color: #000000 }");
        assert_eq!(hex(palette.success), 0xFF33_D17A);
        assert_eq!(hex(palette.warning), 0xFFF5_7900);
        assert_eq!(hex(palette.error), 0xFFCC_0000);
    }

    // With them, the sheet's own colours win -- which is how a theme
    // restyles every status icon at once.
    // Mutation check: ignore the ColorTable and the assertions see the
    // defaults instead.
    #[test]
    fn defined_colors_feed_the_three_status_slots() {
        let palette = palette_for(
            "@define-color success_color #26a269; \
             @define-color warning_color #cd9309; \
             @define-color error_color #e01b24; \
             image { color: #000000 }",
        );
        assert_eq!(hex(palette.success), 0xFF26_A269);
        assert_eq!(hex(palette.warning), 0xFFCD_9309);
        assert_eq!(hex(palette.error), 0xFFE0_1B24);
    }

    // An explicit `-gtk-icon-palette` overrides slot by slot and leaves the
    // rest alone; `currentColor` in it means the node's own colour.
    // Mutation check: replace the whole palette from the declaration instead
    // of overriding named slots and `success` comes back transparent.
    #[test]
    fn gtk_icon_palette_overrides_named_slots_only() {
        let palette = palette_for(
            "image { color: #3584e4; -gtk-icon-palette: warning #ff0000, error currentColor }",
        );
        assert_eq!(hex(palette.warning), 0xFFFF_0000);
        assert_eq!(hex(palette.error), 0xFF35_84E4);
        assert_eq!(hex(palette.success), 0xFF33_D17A);
        assert_eq!(hex(palette.foreground), 0xFF35_84E4);
    }

    // A slot name GTK does not know is ignored, not fatal.
    // Mutation check: panic or clear the palette on an unknown name and this
    // fails.
    #[test]
    fn an_unknown_palette_slot_is_ignored() {
        let palette = palette_for("image { color: #000000; -gtk-icon-palette: bogus #ff0000 }");
        assert_eq!(hex(palette.success), 0xFF33_D17A);
        assert_eq!(hex(palette.foreground), 0xFF00_0000);
    }

    // The cache key is the four slots, packed -- `Palette` holds `f32`s and
    // so is not `Hash`/`Eq`.
}
