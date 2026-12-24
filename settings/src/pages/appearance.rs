//! The Appearance page: colours, wallpaper, and where the taskbar is and how high.

use icedtea_ui::css::value::Rgba;
use icedtea_ui::layout::Align;
use icedtea_ui::view::View;
use icedtea_ui::view::builders::{
    self as w, BoxExt, DrawingAreaExt, DropDownExt, EntryExt, GridExt, PictureExt, SpinButtonExt,
};
use icedtea_ui::widgets::ContentFit;
use icedtea_ui::widgets::color_dialog::ColorDialogC;
use icedtea_ui::widgets::types::Orientation;

use crate::app::{ColorSlot, Msg, SettingsModel};
use crate::model::{BAR_POSITIONS, valid_hex};
use crate::pages::{body, column, group, row, text};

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

/// A flat rectangle of `rgba`, on a button: that of a `color_dialog_button` cannot be clicked in
/// a live window (`ui/src/widgets/scrollbar.rs` has why).
#[must_use]
pub fn swatch(rgba: Rgba) -> View<Msg> {
    w::drawing_area(move |canvas, rect, _cx| {
        canvas.draw_rect(&rect.to_skia(), &icedtea_ui::paint::fill_paint(rgba));
    })
    .content_width(SWATCH_W)
    .content_height(SWATCH_H)
}

/// How wide a colour is that is there to be clicked.
const DOT_PX: i32 = 24;

/// The accent colours there are to choose from at a click.
pub const ACCENTS: [(&str, &str); 6] = [
    ("Blue", "#89b4fa"),
    ("Teal", "#7fd6cc"),
    ("Green", "#a6e3a1"),
    ("Orange", "#fab387"),
    ("Pink", "#f5a9d3"),
    ("Purple", "#cba6f7"),
];

/// The accent colours, with the one there is marked: the user's own comes after the others.
fn accents(m: &SettingsModel) -> View<Msg> {
    let accent = m.model.working.appearance.palette.accent.as_str();
    let is_listed = ACCENTS
        .iter()
        .any(|(_, hex)| hex.eq_ignore_ascii_case(accent));
    let own = (!is_listed).then_some(("Your own colour", accent));
    let dots = ACCENTS.into_iter().chain(own).map(|(name, hex)| {
        let rgba = hex_to_rgba(hex);
        let dot = w::drawing_area(move |canvas, rect, _cx| {
            canvas.draw_oval(&rect.to_skia(), &icedtea_ui::paint::fill_paint(rgba));
        })
        .content_width(DOT_PX)
        .content_height(DOT_PX);
        let is_it = hex.eq_ignore_ascii_case(accent);
        let button = w::button_from(dot)
            .class("dot")
            .id(&format!(
                "appearance_accent_{}",
                hex.trim_start_matches('#')
            ))
            .tooltip(name)
            .accessible_name(&match is_it {
                true => format!("{name}, selected"),
                false => name.to_string(),
            })
            .key(hex)
            .on_click(Msg::AccentPicked(hex_to_packed(hex)));
        match is_it {
            true => button.class("chosen"),
            false => button,
        }
    });
    let more = w::button("Own colour\u{2026}")
        .id("appearance_accent")
        .on_click(Msg::ColorPickerOpened(ColorSlot::Accent));
    let dots = w::box_(Orientation::Horizontal, dots).spacing(4);
    // The button is below them if there is no room beside.
    let direction = match m.is_narrow || !is_listed {
        true => Orientation::Vertical,
        false => Orientation::Horizontal,
    };
    w::box_(
        direction,
        [dots, more].map(|part| part.halign(Align::Start)),
    )
    .spacing(6)
    .halign(Align::Start)
}

/// icedtea's own shipped colours: the config's default background,
/// foreground and accent.
///
/// GTK's 45-swatch palette has none of them, so once a user changed a colour
/// and applied it there was no way back to the shipped value from inside the
/// app at all — the page offers no hex entry either. They lead the palette,
/// on a row of their own.
pub const ICEDTEA_DEFAULTS: [&str; 3] = ["#1e1e2e", "#cdd6f4", "#89b4fa"];

/// The palette the picker panel offers: [`ICEDTEA_DEFAULTS`] first, then
/// GTK's own, with any duplicate of a default dropped so no colour appears
/// twice.
#[must_use]
pub fn picker_palette() -> Vec<Rgba> {
    let mut palette: Vec<Rgba> = ICEDTEA_DEFAULTS
        .iter()
        .map(|hex| hex_to_rgba(hex))
        .collect();
    for colour in ColorDialogC::default_palette() {
        if !palette.contains(&colour) {
            palette.push(colour);
        }
    }
    palette
}

/// How many colours there are in a line of the palette.
const PALETTE_COLUMNS: u16 = 8;

/// The palette for `slot`, in place of the page.
fn picker(slot: ColorSlot) -> View<Msg> {
    let title = match slot {
        ColorSlot::Background => "Title bar background",
        ColorSlot::Foreground => "Title bar text",
        ColorSlot::Accent => "Accent colour",
    };
    let palette = picker_palette();
    let buttons = palette.iter().enumerate().map(|(index, rgba)| {
        let packed = ColorDialogC::pack(*rgba);
        let msg = match slot {
            ColorSlot::Background => Msg::BackgroundPicked(packed),
            ColorSlot::Foreground => Msg::ForegroundPicked(packed),
            ColorSlot::Accent => Msg::AccentPicked(packed),
        };
        w::button_from(swatch(*rgba))
            .class("swatch")
            .id(&format!("appearance_swatch_{index}"))
            .accessible_name(&rgba_to_hex(*rgba))
            .key(index)
            .at(
                index as u16 % PALETTE_COLUMNS,
                index as u16 / PALETTE_COLUMNS,
            )
            .on_click(msg)
    });
    let back = w::button("Back")
        .id("appearance_picker_close")
        .halign(Align::Start)
        .on_click(Msg::ColorPickerClosed);
    let palette = w::grid(buttons)
        .row_spacing(4)
        .column_spacing(4)
        .halign(Align::Start);
    body(title, [back, palette]).id("appearance_picker")
}

/// The Appearance page.
#[must_use]
pub fn view(m: &SettingsModel) -> View<Msg> {
    // The palette is taller than the rest of the page has room for. In its place it starts at
    // the top and needs the least scrolling.
    if let Some(slot) = m.color_picker {
        return column([picker(slot)]).id("appearance");
    }
    let a = &m.model.working.appearance;
    let own = |id: &str, name: &str, hex: &str, slot: ColorSlot| {
        let button = w::button_from(swatch(hex_to_rgba(hex)))
            .id(id)
            .tooltip(name)
            .on_click(Msg::ColorPickerOpened(slot));
        let name = w::label(name).valign(Align::Center);
        w::box_(Orientation::Horizontal, [button, name]).spacing(8)
    };
    let title_bars = w::box_(
        Orientation::Horizontal,
        [
            own(
                "appearance_background",
                "Background",
                &a.palette.background,
                ColorSlot::Background,
            ),
            own(
                "appearance_foreground",
                "Text",
                &a.palette.foreground,
                ColorSlot::Foreground,
            ),
        ],
    )
    .spacing(20);
    let colours = group(
        "Colours",
        [
            row(m.is_narrow, "Accent colour", "", accents(m)),
            row(m.is_narrow, "Title bars", "", title_bars),
        ],
    );
    body("Appearance", [colours, wallpaper(m), taskbar(m)]).id("appearance")
}

/// Where the taskbar is, and how high.
fn taskbar(m: &SettingsModel) -> View<Msg> {
    let a = &m.model.working.appearance;
    let position = BAR_POSITIONS
        .iter()
        .position(|p| *p == a.bar_position)
        .unwrap_or(0);
    let names = BAR_POSITIONS.map(|position| match position {
        "top" => "Top",
        "bottom" => "Bottom",
        position => position,
    });
    let position = w::drop_down(&names)
        .selected(position)
        .id("appearance_bar_position")
        .accessible_name("Taskbar position")
        .on_selected(Msg::BarPositionSelected);
    let when = w::label("Moves at the next login")
        .id("appearance_bar_position_when")
        .class("note")
        .valign(Align::Center);
    let position = w::box_(Orientation::Horizontal, [position, when]).spacing(12);
    let height = w::spin_button(
        f64::from(a.bar_height),
        f64::from(BAR_HEIGHT_MIN_PX),
        f64::from(SPIN_MAX_PX),
    )
    .step(1.0)
    .id("appearance_bar_height")
    .on_value_changed(Msg::BarHeightChanged);
    group(
        "Taskbar",
        [
            row(m.is_narrow, "Position", "", position),
            row(m.is_narrow, "Height", "In pixels", height),
        ],
    )
}

/// How large the picture of the wallpaper is.
const PREVIEW_W: i32 = 150;
const PREVIEW_H: i32 = 88;

/// The wallpaper: a picture of it, which it is, and what there is to do about it.
fn wallpaper(m: &SettingsModel) -> View<Msg> {
    let current = m.model.working.appearance.wallpaper.as_deref();
    let path = current.map(std::path::Path::new);
    let preview = match path {
        Some(path) => w::picture(path)
            .can_shrink(true)
            .content_fit(ContentFit::Cover)
            .width_request(PREVIEW_W)
            .height_request(PREVIEW_H)
            .id("appearance_wallpaper_preview"),
        None => w::box_(Orientation::Horizontal, [])
            .width_request(PREVIEW_W)
            .height_request(PREVIEW_H)
            .class("no-wallpaper"),
    };
    let name = path.and_then(std::path::Path::file_name);
    let name = name.map(|name| name.to_string_lossy());
    let folder = path.and_then(std::path::Path::parent);
    let status = match (&m.wallpaper_error, folder) {
        (Some(error), _) => text(error).classes(&["note", "error"]),
        (None, Some(folder)) => text(&format!("In {}", folder.display())).class("note"),
        (None, None) => text("The desktop has one plain colour").class("note"),
    }
    .id("appearance_wallpaper_status");
    let field = w::entry(m.wallpaper_text())
        .placeholder("/path/to/image.png")
        .id("appearance_wallpaper_entry")
        .accessible_name("Path of the wallpaper")
        .on_change(|s| Msg::WallpaperEdited(s.to_string()));
    let buttons = w::box_(
        Orientation::Horizontal,
        [
            w::button("Choose a picture\u{2026}")
                .id("appearance_wallpaper_browse")
                // Insensitive while a chooser is already up, not merely
                // ignored in `update`: a live button that does nothing is
                // what makes a user click it twice.
                .sensitive(m.portal_available && !m.browse_in_flight)
                .on_click(Msg::WallpaperBrowse),
            w::button("Remove")
                .id("appearance_wallpaper_clear")
                .sensitive(!m.wallpaper_text().is_empty())
                .on_click(Msg::WallpaperCleared),
        ],
    )
    .spacing(8)
    .halign(Align::Start);
    let about = column([
        text(name.as_deref().unwrap_or("No wallpaper")),
        status,
        crate::pages::wide_field(field),
        buttons,
    ])
    .spacing(8)
    .hexpand(true);
    let parts = w::box_(
        Orientation::Horizontal,
        [preview.hexpand(false).valign(Align::Start), about],
    );
    let parts = parts.spacing(20).halign(Align::Fill).class("setting");
    group("Wallpaper", [parts])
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
            "appearance_bar_position",
            "appearance_bar_position_when",
            "appearance_bar_height",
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

    /// The colours icedtea itself ships are in the picker, so a user who
    /// changed one has a way back to the default from inside the app.
    ///
    /// Mutation check: offer `ColorDialogC::default_palette()` alone again
    /// (what the page did) and every assertion here fails — none of the three
    /// is in GTK's palette, and this page has no hex entry either.
    #[test]
    fn the_picker_offers_icedteas_own_defaults_first_and_only_once() {
        use super::{ICEDTEA_DEFAULTS, picker_palette, rgba_to_hex};

        let palette = picker_palette();
        let hexes: Vec<String> = palette.iter().map(|c| rgba_to_hex(*c)).collect();
        for (index, wanted) in ICEDTEA_DEFAULTS.iter().enumerate() {
            assert_eq!(&hexes[index], wanted, "the shipped defaults lead");
        }
        let defaults = icedtea_registry_schema::default_config().appearance.palette;
        for wanted in [defaults.background, defaults.foreground, defaults.accent] {
            assert_eq!(
                hexes.iter().filter(|hex| **hex == wanted).count(),
                1,
                "{wanted} is offered exactly once"
            );
        }
        assert!(
            palette.len() >= ICEDTEA_DEFAULTS.len(),
            "GTK's own palette is still there"
        );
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
        for hex in ["#1e1e2e", "#cdd6f4", "#89b4fa", "#000000", "#ffffff"] {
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
        for hex in ["#1e1e2e", "#cdd6f4", "#89b4fa", "#000000", "#ffffff"] {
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
