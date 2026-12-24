//! The Appearance page: bar position/height, corner radius, snap gap,
//! palette colors, and wallpaper.

use icedtea_registry_schema::ColorScheme;
use icedtea_ui::css::value::Rgba;
use icedtea_ui::layout::{Align, Rect};
use icedtea_ui::paint::fill_paint;
use icedtea_ui::view::View;
use icedtea_ui::view::builders::{
    self as w, BoxExt, DrawingAreaExt, DropDownExt, EntryExt, GridExt, PictureExt, SpinButtonExt,
};
use icedtea_ui::widgets::color_dialog::ColorDialogC;
use icedtea_ui::widgets::types::Orientation;

use crate::app::{ColorSlot, Msg, SettingsModel};
use crate::model::{BAR_POSITIONS, valid_hex};

/// Parse a `#RRGGBB` string into an opaque toolkit colour; falls back to
/// opaque black for anything `valid_hex` rejects (should not happen for
/// values this page itself wrote, but keeps `view` panic-free against a
/// hand-edited db).
#[must_use]
pub fn hex_to_rgba(s: &str) -> Rgba {
    if !valid_hex(s) {
        return Rgba {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        };
    }
    let digits = &s[1..];
    let byte = |i: usize| u8::from_str_radix(&digits[i..i + 2], 16).unwrap_or(0);
    Rgba {
        r: f32::from(byte(0)) / 255.0,
        g: f32::from(byte(2)) / 255.0,
        b: f32::from(byte(4)) / 255.0,
        a: 1.0,
    }
}

/// Format a colour's channels (alpha ignored — the palette has no
/// transparency concept) as `#RRGGBB`.
#[must_use]
pub fn rgba_to_hex(c: Rgba) -> String {
    let chan = |v: f32| {
        if v.is_nan() {
            0
        } else {
            (v.clamp(0.0, 1.0) * 255.0).round() as u8
        }
    };
    format!("#{:02x}{:02x}{:02x}", chan(c.r), chan(c.g), chan(c.b))
}

/// The value a `color_dialog_button` carries for `s` (M3 P5-D23: the colour
/// rides `PropName::Value` as a packed `f64`).
#[must_use]
pub fn hex_to_packed(s: &str) -> f64 {
    ColorDialogC::pack(hex_to_rgba(s))
}

/// The hex a `color_dialog_button`'s `on_value_changed` payload means.
/// `ColorDialogC::unpack` already yields opaque black for a non-finite or
/// out-of-range value, so this never panics on a hostile model.
#[must_use]
pub fn packed_to_hex(packed: f64) -> String {
    rgba_to_hex(ColorDialogC::unpack(packed))
}

/// Wallpaper validation now lives in the toolkit-free [`crate::model`] so the
/// IPC workers can reach it without depending on this UI page (moved out of
/// here per a lex-review finding). Re-exported so existing
/// `pages::appearance::{validate_wallpaper, WALLPAPER_EXTENSIONS}` call sites
/// and this module's own tests keep resolving.
pub use crate::model::{WALLPAPER_EXTENSIONS, validate_wallpaper};

/// The pixel value a `SpinButton` on this page reports, as the config stores
/// it.
///
/// The GTK page took `sb.value() as i32` over a `0.0..=256.0` adjustment; the
/// toolkit's `SpinButtonC` clamps to its own bounds too, but a hand-edited db
/// or a future range change must not be able to write a negative bar height,
/// and `as i32` on a NaN is 0 by saturation rather than by intent. Rounding
/// (not truncating) is what a 27.999 step lands on.
#[must_use]
pub fn spin_px(v: f64) -> i32 {
    if !v.is_finite() {
        return if v.is_sign_positive() && v.is_infinite() {
            SPIN_MAX_PX
        } else {
            0
        };
    }
    v.round().clamp(0.0, f64::from(SPIN_MAX_PX)) as i32
}

/// The upper bound every pixel spin button on this page shares, matching the
/// GTK `SpinButton::with_range(0.0, 256.0, 1.0)` adjustments.
pub const SPIN_MAX_PX: i32 = 256;

/// The least bar height the registry takes.
pub const BAR_HEIGHT_MIN_PX: i32 = 1;

/// How wide and tall a colour swatch draws.
const SWATCH_W: i32 = 40;
const SWATCH_H: i32 = 22;

/// A flat rectangle of `rgba`, with an edge: the colour may be that of what is
/// around it.
///
/// Deviation P2-D11: `color_dialog_button`'s own chrome lives on a subnode
/// that never gets a taffy allocation, so `ColorDialogButtonC::on_event`'s
/// `local_rect` is always `None` and the widget cannot be clicked in a live
/// window (`ui/src/widgets/scrollbar.rs:309-317` documents the same shape).
/// A `drawing_area` is an ordinary leaf with a real allocation, a real probe
/// point, and P0's three-argument `Prop::Draw`.
#[must_use]
pub fn swatch(rgba: Rgba) -> View<Msg> {
    w::drawing_area(move |canvas, rect, cx| {
        let edge = crate::pages::displays::canvas::colour(cx, "control_border");
        canvas.draw_rect(&rect.to_skia(), &fill_paint(edge));
        let (w, h) = (rect.width - 2.0, rect.height - 2.0);
        let inner = Rect::new(rect.x + 1.0, rect.y + 1.0, w, h);
        canvas.draw_rect(&inner.to_skia(), &fill_paint(rgba));
    })
    .content_width(SWATCH_W)
    .content_height(SWATCH_H)
}

/// The modes as the page offers them.
pub const MODES: [(ColorScheme, &str); 2] =
    [(ColorScheme::Light, "Light"), (ColorScheme::Dark, "Dark")];

/// The palette the picker panel offers: the colours `scheme` itself has,
/// background, foreground and accent, then GTK's own 45, with any duplicate
/// dropped so no colour appears twice.
///
/// GTK's do not have those of icedtea, and the page offers no hex entry, so
/// without them there would be no way back from a colour once chosen.
#[must_use]
pub fn picker_palette(scheme: ColorScheme) -> Vec<Rgba> {
    let own = scheme.palette();
    let own = [own.background, own.foreground, own.accent];
    let mut palette: Vec<Rgba> = own.iter().map(|hex| hex_to_rgba(hex)).collect();
    for colour in ColorDialogC::default_palette() {
        if !palette.contains(&colour) {
            palette.push(colour);
        }
    }
    palette
}

/// The palette panel, shown while `m.color_picker` names a slot.
fn picker(slot: ColorSlot, scheme: ColorScheme) -> View<Msg> {
    let palette = picker_palette(scheme);
    let columns = 5u16;
    let buttons = palette.iter().enumerate().map(|(index, rgba)| {
        let packed = ColorDialogC::pack(*rgba);
        let msg = match slot {
            ColorSlot::Background => Msg::BackgroundPicked(packed),
            ColorSlot::Foreground => Msg::ForegroundPicked(packed),
            ColorSlot::Accent => Msg::AccentPicked(packed),
        };
        w::button_from(swatch(*rgba))
            .id(&format!("appearance_swatch_{index}"))
            .key(index)
            .at(index as u16 % columns, index as u16 / columns)
            .on_click(msg)
    });
    w::box_(
        Orientation::Vertical,
        [
            w::grid(buttons).row_spacing(4).column_spacing(4),
            w::button("Close")
                .id("appearance_picker_close")
                .halign(Align::Start)
                .on_click(Msg::ColorPickerClosed),
        ],
    )
    .id("appearance_picker")
}

/// The Appearance page.
#[must_use]
pub fn view(m: &SettingsModel) -> View<Msg> {
    // Deviation P2-D18: a picker is 45 swatches (9 rows), taller than the rest
    // of the page has room for. It replaces the other rows while a slot is
    // open, so it starts at the top and needs the least scrolling. This
    // changes no id `opening_a_slot_reveals_the_palette_panel` asserts on, and
    // the rest-state gate never opens a picker.
    let scheme = m.model.working.appearance.color_scheme;
    if let Some(slot) = m.color_picker {
        return w::grid(crate::pages::wide_row(0, picker(slot, scheme)))
            .row_spacing(10)
            .column_spacing(16)
            .margin(16, 16, 16, 16)
            .id("appearance");
    }

    let a = &m.model.working.appearance;
    let position = BAR_POSITIONS
        .iter()
        .position(|p| *p == a.bar_position)
        .unwrap_or(0);

    // What the title bars will have, of the user's and the mode's own.
    let palette = a.palette.shown(scheme);

    let mut children: Vec<View<Msg>> = Vec::new();
    children.extend(crate::pages::labeled_row(
        0,
        "Mode",
        w::drop_down(&MODES.map(|(_, name)| name))
            .selected(MODES.iter().position(|(it, _)| *it == scheme).unwrap_or(0))
            .id("appearance_color_scheme")
            .halign(Align::Start)
            .on_selected(Msg::ColorSchemeSelected),
    ));
    children.extend(crate::pages::labeled_row(
        1,
        "Bar position",
        w::box_(
            Orientation::Horizontal,
            [
                w::drop_down(&BAR_POSITIONS)
                    .selected(position)
                    .id("appearance_bar_position")
                    .on_selected(Msg::BarPositionSelected),
                w::label("Moves at the next login")
                    .id("appearance_bar_position_when")
                    .valign(Align::Center),
            ],
        )
        .spacing(8)
        .halign(Align::Start),
    ));
    children.extend(crate::pages::labeled_row(
        2,
        "Bar height",
        w::spin_button(
            f64::from(a.bar_height),
            f64::from(BAR_HEIGHT_MIN_PX),
            f64::from(SPIN_MAX_PX),
        )
        .step(1.0)
        .id("appearance_bar_height")
        .on_value_changed(Msg::BarHeightChanged),
    ));
    children.extend(crate::pages::labeled_row(
        3,
        "Corner radius",
        w::spin_button(f64::from(a.corner_radius), 0.0, f64::from(SPIN_MAX_PX))
            .step(1.0)
            .id("appearance_corner_radius")
            .on_value_changed(Msg::CornerRadiusChanged),
    ));
    for (index, (text, hex, slot, id)) in [
        (
            "Background",
            palette.background.as_str(),
            ColorSlot::Background,
            "appearance_background",
        ),
        (
            "Foreground",
            palette.foreground.as_str(),
            ColorSlot::Foreground,
            "appearance_foreground",
        ),
        (
            "Accent",
            palette.accent.as_str(),
            ColorSlot::Accent,
            "appearance_accent",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        children.extend(crate::pages::labeled_row(
            4 + index as u16,
            text,
            w::button_from(swatch(hex_to_rgba(hex)))
                .id(id)
                .halign(Align::Start)
                .on_click(Msg::ColorPickerOpened(slot)),
        ));
    }
    children.extend(crate::pages::labeled_row(
        7,
        "Wallpaper",
        crate::pages::wide_field(
            w::entry(m.wallpaper_text())
                .placeholder("/path/to/image.png")
                .id("appearance_wallpaper_entry")
                .on_change(|s| Msg::WallpaperEdited(s.to_string())),
        ),
    ));
    children.extend(crate::pages::wide_row(
        8,
        w::box_(
            Orientation::Horizontal,
            [
                w::button("Choose\u{2026}")
                    .id("appearance_wallpaper_browse")
                    // Insensitive while a chooser is already up, not merely
                    // ignored in `update`: a live button that does nothing is
                    // what makes a user click it twice.
                    .sensitive(m.portal_available && !m.browse_in_flight)
                    .on_click(Msg::WallpaperBrowse),
                w::button("Clear")
                    .id("appearance_wallpaper_clear")
                    .on_click(Msg::WallpaperCleared),
            ],
        )
        .halign(Align::Start),
    ));
    children.extend(crate::pages::wide_row(9, wallpaper_status(m)));

    w::grid(children)
        .row_spacing(10)
        .column_spacing(16)
        .margin(16, 16, 16, 16)
        .id("appearance")
}

/// The row under the wallpaper buttons: the error, or a preview of the image
/// the model currently holds, or nothing to say.
fn wallpaper_status(m: &SettingsModel) -> View<Msg> {
    if let Some(error) = &m.wallpaper_error {
        return w::label(error)
            .halign(Align::Start)
            .classes(&["error"])
            .id("appearance_wallpaper_status");
    }
    match &m.model.working.appearance.wallpaper {
        Some(path) => w::picture(std::path::Path::new(path))
            .can_shrink(true)
            .width_request(128)
            .height_request(72)
            .halign(Align::Start)
            .id("appearance_wallpaper_status"),
        None => w::label("No wallpaper")
            .halign(Align::Start)
            .id("appearance_wallpaper_status"),
    }
}

#[cfg(test)]
mod tests {
    use super::{hex_to_packed, hex_to_rgba, packed_to_hex, rgba_to_hex, view};
    use icedtea_ui::anim::{Clock, ManualClock};
    use icedtea_ui::css::cascade::CompiledSheet;
    use icedtea_ui::icons::IconTheme;
    use icedtea_ui::text::FontDatabase;
    use icedtea_ui::view::App;

    /// Lay the page out with no compositor and collect every node id.
    fn ids_of(m: crate::app::SettingsModel) -> Vec<String> {
        let sheet = CompiledSheet::compile(icedtea_ui::BUNDLED_ADWAITA_LIGHT);
        let clock: std::rc::Rc<dyn Clock> = std::rc::Rc::new(ManualClock::new());
        let probe = App::new(m, crate::app::update, view)
            .probe(
                (480, 420),
                sheet,
                FontDatabase::new(),
                IconTheme::from_env(),
                clock,
            )
            .expect("the appearance page lays out");
        probe
            .root()
            .descendants()
            .filter_map(|n| n.id().map(|id| id.as_str().to_string()))
            .collect()
    }

    #[test]
    fn the_page_carries_every_id_its_gates_address() {
        let (m, _workers) = crate::app::tests::test_model();
        let ids = ids_of(m);
        for id in [
            "appearance_color_scheme",
            "appearance_bar_position",
            "appearance_bar_position_when",
            "appearance_bar_height",
            "appearance_corner_radius",
            "appearance_background",
            "appearance_foreground",
            "appearance_accent",
            "appearance_wallpaper_entry",
            "appearance_wallpaper_browse",
            "appearance_wallpaper_clear",
        ] {
            assert!(
                ids.contains(&id.to_string()),
                "{id} is missing from {ids:?}"
            );
        }
        assert!(
            !ids.iter().any(|id| id.starts_with("appearance_swatch_")),
            "the palette panel is closed until a slot is opened"
        );
    }

    /// The word on when the bar moves is level with the choice before it.
    // Mutation check: leave out its alignment.
    #[test]
    fn a_word_beside_a_control_is_level_with_it() {
        let (m, _workers) = crate::app::tests::test_model();
        let probe = crate::app::tests::probe_of(m);
        let [word, control] =
            ["appearance_bar_position_when", "appearance_bar_position"].map(|id| {
                let mut nodes = probe.root().descendants();
                let node = nodes.find(|node| node.id().is_some_and(|it| it.as_str() == id));
                let at = probe.allocation(&node.expect(id)).expect("a place");
                (at.border_box.y, at.border_box.height)
            });
        let middle = |(y, height): (f32, f32)| y + height / 2.0;
        assert!((middle(word) - middle(control)).abs() <= 1.0);
        // As tall as the row, it would have its text at the top.
        assert!(word.1 < control.1, "{word:?} {control:?}");
    }

    #[test]
    fn opening_a_slot_reveals_the_palette_panel() {
        let (mut m, _workers) = crate::app::tests::test_model();
        m.color_picker = Some(crate::app::ColorSlot::Foreground);
        let ids = ids_of(m);
        assert!(ids.contains(&"appearance_picker".to_string()));
        assert!(ids.contains(&"appearance_picker_close".to_string()));
        assert!(
            ids.contains(&"appearance_swatch_0".to_string()),
            "one button per palette entry"
        );
    }

    /// The colours the mode has itself are in the picker, so a user who
    /// changed one has a way back from inside the app.
    ///
    /// Mutation check: offer `ColorDialogC::default_palette()` alone.
    #[test]
    fn the_picker_offers_the_modes_own_colours_first_and_only_once() {
        use super::{picker_palette, rgba_to_hex};
        for scheme in icedtea_registry_schema::ColorScheme::ALL {
            let palette = picker_palette(scheme);
            let hexes: Vec<String> = palette.iter().map(|c| rgba_to_hex(*c)).collect();
            let own = scheme.palette();
            let own = [own.background, own.foreground, own.accent];
            assert_eq!(hexes[..3], own, "they lead");
            for wanted in own {
                assert_eq!(hexes.iter().filter(|hex| **hex == wanted).count(), 1);
            }
            assert!(palette.len() > 40, "GTK's own palette is still there");
        }
    }

    /// A relative path is resolved against the directory it was typed in, not
    /// stored verbatim for the compositor to resolve against *its* own
    /// working directory (where it silently never loads).
    ///
    /// Mutation check: drop the absolutising branch in `validate_wallpaper`
    /// and the stored path is `wall.png`, which fails `is_absolute`.
    #[test]
    fn a_relative_wallpaper_path_is_stored_absolute() {
        use super::validate_wallpaper;

        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("wall.png"), b"pixels").expect("write the image");
        // `set_current_dir` is process-global, so this test names the file
        // relative to a directory it makes *under* the current one rather
        // than changing where the process stands.
        let cwd = std::env::current_dir().expect("a working directory");
        let relative = pathdiff(&cwd, dir.path());

        let stored = validate_wallpaper(&relative).expect("the image validates");
        assert!(
            stored.is_absolute(),
            "a relative path is absolutised before it reaches the config: {}",
            stored.display()
        );
        assert_eq!(
            std::fs::canonicalize(dir.path().join("wall.png")).expect("canonical"),
            stored
        );
    }

    /// `to`'s `wall.png` expressed relative to `from`, the `../..` way.
    fn pathdiff(from: &std::path::Path, to: &std::path::Path) -> String {
        let mut up = String::new();
        let mut base = from;
        loop {
            if let Ok(rest) = to.strip_prefix(base) {
                return format!("{up}{}/wall.png", rest.display());
            }
            base = base.parent().expect("a common ancestor exists");
            up.push_str("../");
        }
    }

    #[test]
    fn the_wallpaper_status_row_shows_the_error_when_there_is_one() {
        let (mut m, _workers) = crate::app::tests::test_model();
        m.wallpaper_error = Some("No such file: /nope.png".to_string());
        let ids = ids_of(m);
        assert!(ids.contains(&"appearance_wallpaper_status".to_string()));
    }

    /// Mutation check: make `hex_to_rgba` divide by 256.0 instead of 255.0;
    /// this round trip fails on `#ffffff`. Restore.
    #[test]
    fn hex_rgba_round_trips() {
        for hex in ["#241f31", "#f6f5f4", "#26a269", "#000000", "#ffffff"] {
            let rgba = hex_to_rgba(hex);
            assert_eq!(rgba_to_hex(rgba), hex);
        }
    }

    #[test]
    fn invalid_hex_falls_back_to_black_without_panicking() {
        let black = hex_to_rgba("not-a-color");
        assert_eq!(rgba_to_hex(black), "#000000");
        assert_eq!(
            black.a, 1.0,
            "the fallback is opaque black, not transparent"
        );
    }

    /// A `ColorDialogButton` carries its colour as a packed f64 (M3 P5-D23),
    /// so the page's hex strings have to survive that packing exactly.
    ///
    /// Mutation check: swap `pack`/`unpack` in `packed_to_hex`; this fails.
    #[test]
    fn packed_round_trips_through_the_color_dialog_packing() {
        for hex in ["#241f31", "#f6f5f4", "#26a269", "#000000", "#ffffff"] {
            assert_eq!(packed_to_hex(hex_to_packed(hex)), hex);
        }
    }

    #[test]
    fn a_nonsense_packed_value_is_black_not_a_panic() {
        assert_eq!(packed_to_hex(f64::NAN), "#000000");
        assert_eq!(packed_to_hex(-1.0), "#000000");
    }

    #[test]
    fn wallpaper_validation_rejects_a_missing_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("nope.png");
        let err = super::validate_wallpaper(&missing.display().to_string())
            .expect_err("a path that does not exist must not validate");
        assert!(
            err.contains("No such file"),
            "the message names the failure: {err:?}"
        );
    }

    #[test]
    fn wallpaper_validation_rejects_an_unknown_extension() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("wallpaper.txt");
        std::fs::write(&path, b"not an image").expect("write the file");
        let err = super::validate_wallpaper(&path.display().to_string())
            .expect_err("an existing non-image must not validate");
        assert!(
            err.contains("Unsupported image type"),
            "the message names the failure: {err:?}"
        );
    }

    #[test]
    fn wallpaper_validation_accepts_every_supported_extension() {
        let dir = tempfile::tempdir().expect("tempdir");
        for ext in super::WALLPAPER_EXTENSIONS {
            let path = dir.path().join(format!("wallpaper.{ext}"));
            std::fs::write(&path, b"pixels").expect("write the file");
            assert_eq!(
                super::validate_wallpaper(&path.display().to_string()).expect("validates"),
                path,
                "`.{ext}` is in WALLPAPER_EXTENSIONS"
            );
        }
    }

    #[test]
    fn wallpaper_validation_is_case_insensitive_about_the_extension() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("Wallpaper.PNG");
        std::fs::write(&path, b"pixels").expect("write the file");
        assert_eq!(
            super::validate_wallpaper(&path.display().to_string()).expect("validates"),
            path
        );
    }

    #[test]
    fn wallpaper_validation_rejects_a_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = super::validate_wallpaper(&dir.path().display().to_string())
            .expect_err("a directory is not a wallpaper");
        assert!(err.contains("Not a file"), "{err:?}");
    }

    #[test]
    fn spin_px_clamps_and_rounds_without_panicking() {
        assert_eq!(super::spin_px(0.0), 0);
        assert_eq!(super::spin_px(27.4), 27);
        assert_eq!(super::spin_px(27.6), 28);
        assert_eq!(super::spin_px(-5.0), 0, "below the range floor");
        assert_eq!(super::spin_px(9_000.0), 256, "above the range ceiling");
        assert_eq!(
            super::spin_px(f64::NAN),
            0,
            "a non-finite value is not a panic"
        );
        assert_eq!(super::spin_px(f64::INFINITY), 256);
    }
}
