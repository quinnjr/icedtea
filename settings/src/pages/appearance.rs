//! The Appearance page: colours, wallpaper, and where the taskbar is and how high.

use icedtea_registry_schema::appearance::BAR_HEIGHTS;
use icedtea_registry_schema::{ColorScheme, Palette, WallpaperSet};
use icedtea_ui::css::value::Rgba;
use icedtea_ui::layout::{Align, Rect};
use icedtea_ui::paint::fill_paint;
use icedtea_ui::view::View;
use icedtea_ui::view::builders::{
    self as w, BoxExt, DrawingAreaExt, DropDownExt, EntryExt, GridExt, SpinButtonExt,
};
use icedtea_ui::widgets::color_dialog::ColorDialogC;
use icedtea_ui::widgets::picture::{DecodedPicture, picture_sized};
use icedtea_ui::widgets::types::Orientation;

use crate::app::{ColorSlot, Msg, SettingsModel};
use crate::model::{BAR_POSITIONS, valid_hex};
use crate::pages::{body, column, group, row, text};
use crate::wallpaper::{PREVIEW_H, PREVIEW_W};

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

/// How wide and tall a colour swatch draws.
const SWATCH_W: i32 = 40;
const SWATCH_H: i32 = 22;

/// A flat rectangle of `rgba`, on a button, with an edge: the colour may be that of what is around
/// it. That of a `color_dialog_button` cannot be clicked in a live window
/// (`ui/src/widgets/scrollbar.rs` has why).
#[must_use]
pub fn swatch(rgba: Rgba) -> View<Msg> {
    w::drawing_area(move |canvas, rect, cx| {
        let edge = crate::pages::displays::canvas::colour(cx, "control_border");
        let (edge, fill) = (fill_paint(edge), fill_paint(rgba));
        icedtea_ui::scale::draw_framed(canvas, &rect, 1.0, &edge, &fill);
    })
    .content_width(SWATCH_W)
    .content_height(SWATCH_H)
}

/// How wide a colour is that is there to be clicked.
const DOT_PX: i32 = 24;

/// The accent colours there are to choose from at a click, for the light mode and for the dark one,
/// besides the one that each mode has itself.
pub const ACCENTS: [(&str, [&str; 2]); 5] = [
    ("Teal", ["#0f6e6a", "#7fd6cc"]),
    ("Green", ["#2f6f2b", "#a6e3a1"]),
    ("Orange", ["#a34a08", "#fab387"]),
    ("Pink", ["#a82f74", "#f5a9d3"]),
    ("Purple", ["#6b3fc0", "#cba6f7"]),
];

/// Which of [`ACCENTS`] `hex` is, in whichever mode.
fn listed_accent(hex: &str) -> Option<[&'static str; 2]> {
    let mut all = ACCENTS.into_iter().map(|(_, both)| both);
    all.find(|both| both.iter().any(|one| one.eq_ignore_ascii_case(hex)))
}

/// The one of `both` that is for `scheme`.
fn accent_for(scheme: ColorScheme, both: [&'static str; 2]) -> &'static str {
    let [light, dark] = both;
    match scheme {
        ColorScheme::Light => light,
        ColorScheme::Dark => dark,
    }
}

/// What an accent colour is in `scheme`: one of [`ACCENTS`] is there in the shade for that, and any
/// other is as it was.
#[must_use]
pub fn accent_in(scheme: ColorScheme, hex: &str) -> &str {
    listed_accent(hex).map_or(hex, |both| accent_for(scheme, both))
}

/// The accent colours, with the one there is marked: the user's own comes after the others, and
/// before it the one that is saved, to go back to.
fn accents(m: &SettingsModel) -> View<Msg> {
    let scheme = m.model.working.appearance.color_scheme;
    let shown = |palette: &Palette| {
        let hex = palette.shown(scheme).accent;
        accent_in(scheme, &hex).to_string()
    };
    let accent = shown(&m.model.working.appearance.palette);
    let saved = shown(&m.model.saved.appearance.palette);
    let built_in = scheme.palette().accent;
    let mut listed = vec![("Blue", built_in.as_str())];
    listed.extend(ACCENTS.map(|(name, both)| (name, accent_for(scheme, both))));
    let is_listed = |hex: &str| listed.iter().any(|(_, it)| it.eq_ignore_ascii_case(hex));
    let is_new = !saved.eq_ignore_ascii_case(&accent);
    let own = [
        ("Your saved colour", saved.as_str(), is_new),
        ("Your own colour", accent.as_str(), true),
    ];
    let own = own
        .into_iter()
        .filter(|(_, hex, is_one)| *is_one && !is_listed(hex));
    let own: Vec<_> = own.map(|(name, hex, _)| (name, hex)).collect();
    let has_own = !own.is_empty();
    let dots = listed.iter().copied().chain(own).map(|(name, hex)| {
        let rgba = hex_to_rgba(hex);
        let dot = w::drawing_area(move |canvas, rect, _cx| {
            canvas.draw_oval(&rect.to_skia(), &fill_paint(rgba));
        })
        .content_width(DOT_PX)
        .content_height(DOT_PX);
        let is_it = hex.eq_ignore_ascii_case(&accent);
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
    let direction = match m.is_narrow || has_own {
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

/// The modes as the page offers them.
pub const MODES: [(ColorScheme, &str); 2] =
    [(ColorScheme::Light, "Light"), (ColorScheme::Dark, "Dark")];

/// How large the picture of a mode is.
const PREVIEW: (i32, i32) = (196, 92);

/// What is behind the windows in the picture of a mode.
fn preview_desk(scheme: ColorScheme) -> &'static str {
    match scheme {
        ColorScheme::Light => "#a9bfe6",
        ColorScheme::Dark => "#4a4a4a",
    }
}

/// A picture of the desktop in `scheme`, with that `accent`: a window over the taskbar, in the
/// colours that they have in that mode, whichever there is now.
fn preview(scheme: ColorScheme, accent: Rgba) -> View<Msg> {
    let [desk, window, text, bar] = [
        preview_desk(scheme),
        scheme.token("raised_bg"),
        scheme.token("text_dim"),
        scheme.token("bar_bg"),
    ]
    .map(hex_to_rgba);
    // In px from the top left corner of a picture as large as `PREVIEW`.
    let parts = [
        ((0.0, 0.0, 196.0, 92.0), desk),
        ((43.0, 16.0, 110.0, 50.0), window),
        ((55.0, 30.0, 50.0, 5.0), text),
        ((55.0, 42.0, 31.0, 8.0), accent),
        ((0.0, 79.0, 196.0, 13.0), bar),
    ];
    let (width, height) = PREVIEW;
    w::drawing_area(move |canvas, rect, _cx| {
        for ((x, y, width, height), colour) in parts {
            let part = Rect::new(rect.x + x, rect.y + y, width, height);
            icedtea_ui::scale::draw_rect(canvas, &part, &fill_paint(colour));
        }
    })
    .content_width(width)
    .content_height(height)
}

/// The modes, each with a picture of it, and the one that is chosen marked. It is that of the
/// desktop, and of this window, once it is applied.
fn modes(m: &SettingsModel) -> View<Msg> {
    let a = &m.model.working.appearance;
    let picks = MODES.iter().enumerate().map(|(index, (scheme, name))| {
        let accent = a.palette.shown(*scheme).accent;
        let accent = hex_to_rgba(accent_in(*scheme, &accent));
        pick(preview(*scheme, accent), name, *scheme == a.color_scheme)
            .id(&format!("appearance_mode_{}", scheme.name()))
            .key(scheme.name())
            .on_click(Msg::ColorSchemeSelected(index))
    });
    let picks = w::box_(Orientation::Horizontal, picks).spacing(16);
    group("Mode", [picks.halign(Align::Start).class("setting")])
}

/// What the colours are called that a mode itself has.
const OWN_NAMES: [&str; 3] = [
    "Title bars of this mode",
    "Title bar text of this mode",
    "Accent colour of this mode",
];

/// What the colours of GTK's palette are called, in its order.
fn gtk_names() -> impl Iterator<Item = String> {
    let hues = [
        "blue", "green", "yellow", "orange", "red", "purple", "brown",
    ];
    let shades = ["Very light ", "Light ", "", "Dark ", "Very dark "];
    let hues = hues
        .into_iter()
        .flat_map(move |hue| shades.map(|shade| format!("{shade}{hue}")));
    let greys = ["Light", "Dark"]
        .into_iter()
        .flat_map(|shade| (1..=4).map(move |number| format!("{shade} grey {number}")));
    let white = std::iter::once("White".to_string());
    hues.chain(white).chain(greys).chain(["Black".to_string()])
}

/// The palette the picker panel offers, with what each colour is called: those that `scheme` itself
/// has first, then GTK's own, with any duplicate dropped so no colour appears twice.
///
/// GTK's do not have those of icedtea, and the page has no field to type one in.
#[must_use]
pub fn picker_palette(scheme: ColorScheme) -> Vec<(String, Rgba)> {
    let own = scheme.palette();
    let own = OWN_NAMES
        .into_iter()
        .zip([own.background, own.foreground, own.accent]);
    let own = own.map(|(name, hex)| (name.to_string(), hex_to_rgba(&hex)));
    let mut palette: Vec<(String, Rgba)> = own.collect();
    for (name, colour) in gtk_names().zip(ColorDialogC::default_palette()) {
        if !palette.iter().any(|(_, listed)| *listed == colour) {
            palette.push((capitalised(&name), colour));
        }
    }
    palette
}

fn capitalised(name: &str) -> String {
    let mut chars = name.chars();
    let first = chars.next().into_iter().flat_map(char::to_uppercase);
    first.chain(chars.clone()).collect()
}

/// How many colours there are in a line of the palette.
const PALETTE_COLUMNS: u16 = 8;

/// The palette for `slot`, in place of the page, with the colour that there is marked.
fn picker(m: &SettingsModel, slot: ColorSlot) -> View<Msg> {
    let appearance = &m.model.working.appearance;
    let scheme = appearance.color_scheme;
    let colours = appearance.palette.shown(scheme);
    let (title, hex) = match slot {
        ColorSlot::Background => ("Title bar background", &colours.background),
        ColorSlot::Foreground => ("Title bar text", &colours.foreground),
        ColorSlot::Accent => ("Accent colour", &colours.accent),
    };
    let current = rgba_to_hex(hex_to_rgba(hex));
    let palette = picker_palette(scheme);
    let is_listed = palette
        .iter()
        .any(|(_, rgba)| rgba_to_hex(*rgba) == current);
    let buttons = palette.iter().enumerate().map(|(index, (name, rgba))| {
        let hex = rgba_to_hex(*rgba);
        let is_it = hex == current;
        let packed = ColorDialogC::pack(*rgba);
        let msg = match slot {
            ColorSlot::Background => Msg::BackgroundPicked(packed),
            ColorSlot::Foreground => Msg::ForegroundPicked(packed),
            ColorSlot::Accent => Msg::AccentPicked(packed),
        };
        let classes: &[&str] = if is_it {
            &["swatch", "chosen"]
        } else {
            &["swatch"]
        };
        w::button_from(swatch(*rgba))
            .classes(classes)
            .id(&format!("appearance_swatch_{index}"))
            .tooltip(&format!("{name} ({hex})"))
            .accessible_name(&match is_it {
                true => format!("{name}, selected"),
                false => name.clone(),
            })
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
    let mut parts = vec![back, palette];
    if !is_listed {
        let note = text(&format!(
            "The colour that is set, {current}, is not one of these."
        ));
        parts.insert(1, note.class("note").id("appearance_picker_current"));
    }
    body(title, parts).id("appearance_picker")
}

/// The Appearance page.
#[must_use]
pub fn view(m: &SettingsModel) -> View<Msg> {
    // The palette is taller than the rest of the page has room for. In its place it starts at
    // the top and needs the least scrolling.
    if let Some(slot) = m.color_picker {
        return column([picker(m, slot)]).id("appearance");
    }
    let a = &m.model.working.appearance;
    // What the title bars will have, of the user's and the mode's own.
    let palette = a.palette.shown(a.color_scheme);
    let own = |id: &str, name: &str, hex: &str, slot: ColorSlot| {
        let button = w::button_from(swatch(hex_to_rgba(hex)))
            .id(id)
            .tooltip(name)
            .on_click(Msg::ColorPickerOpened(slot));
        let name = w::label(name).valign(Align::Center);
        w::box_(Orientation::Horizontal, [button, name]).spacing(8)
    };
    let built_in = a.color_scheme.palette();
    let is_own =
        palette.background != built_in.background || palette.foreground != built_in.foreground;
    let follow = w::button("Follow the mode")
        .id("appearance_title_bars_auto")
        .sensitive(is_own)
        .on_click(Msg::TitleBarsFollowMode);
    let title_bars = w::box_(
        Orientation::Horizontal,
        [
            own(
                "appearance_background",
                "Background",
                &palette.background,
                ColorSlot::Background,
            ),
            own(
                "appearance_foreground",
                "Text",
                &palette.foreground,
                ColorSlot::Foreground,
            ),
        ],
    )
    .spacing(16);
    let title_bars = [title_bars, follow].map(|part| part.halign(Align::Start));
    let title_bars = w::box_(Orientation::Vertical, title_bars).spacing(6);
    let colours = group(
        "Colours",
        [
            row(m.is_narrow, "Accent colour", "", accents(m)),
            row(m.is_narrow, "Title bars", "", title_bars),
        ],
    );
    body("Appearance", [modes(m), colours, wallpaper(m), taskbar(m)]).id("appearance")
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
        f64::from(*BAR_HEIGHTS.start()),
        f64::from(*BAR_HEIGHTS.end()),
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

/// The wallpapers that come with the desktop, as the page offers them.
pub const SETS: [(WallpaperSet, &str); 3] = [
    (WallpaperSet::Waves, "Waves"),
    (WallpaperSet::IceCubes, "Ice cubes"),
    (WallpaperSet::Ripples, "Ripples"),
];

/// How large the picture of one of them is.
const SET_PREVIEW: (i32, i32) = (128, 72);

/// `picture` in a box as large as it is to be, which is there without it as well.
fn thumbnail(picture: Option<&DecodedPicture>, (width, height): (i32, i32)) -> View<Msg> {
    let shown = match picture {
        Some(picture) => picture_sized(picture, width, height).key("picture"),
        None => w::box_(Orientation::Horizontal, [])
            .key("none")
            .class("no-wallpaper"),
    };
    shown.width_request(width).height_request(height)
}

/// One of a row to choose from, which has a picture over its name.
fn pick(picture: View<Msg>, name: &str, is_it: bool) -> View<Msg> {
    let label = w::label(name).halign(Align::Center).class("pick-name");
    let content = w::box_(Orientation::Vertical, [picture, label]);
    let pick = w::button_from(content).class("pick");
    match is_it {
        true => pick
            .class("chosen")
            .accessible_name(&format!("{name}, selected")),
        false => pick.accessible_name(name),
    }
}

/// The wallpapers of our own, as they are in the mode that is chosen, and the one that there is
/// marked: none if it is a picture of the user's own.
fn sets(m: &SettingsModel) -> View<Msg> {
    let a = &m.model.working.appearance;
    let picks = SETS.iter().enumerate().map(|(index, (set, name))| {
        let is_it = a.wallpaper.is_none() && a.wallpaper_set == *set;
        pick(thumbnail(m.set_preview(*set), SET_PREVIEW), name, is_it)
            .id(&format!("appearance_wallpaper_{}", set.name()))
            .key(set.name())
            .on_click(Msg::WallpaperSetSelected(index))
    });
    let picks = w::box_(Orientation::Horizontal, picks).spacing(8);
    picks.halign(Align::Start).class("setting")
}

/// The wallpaper: those of our own, and what there is to do for one of the user's, with a picture
/// of it if there is one.
fn wallpaper(m: &SettingsModel) -> View<Msg> {
    let current = m.model.working.appearance.wallpaper.as_deref();
    let path = current.map(std::path::Path::new);
    let preview = path.map(|_| {
        let picture = m.preview.as_ref().and_then(|it| it.as_ref().ok());
        thumbnail(picture, (PREVIEW_W, PREVIEW_H))
            .id("appearance_wallpaper_preview")
            .hexpand(false)
            .valign(Align::Start)
    });
    let error = match &m.preview {
        Some(Err(error)) if m.wallpaper_error.is_none() && path.is_some() => Some(error),
        _ => m.wallpaper_error.as_ref(),
    };
    let name = path.and_then(std::path::Path::file_name);
    let name = name.map(|name| name.to_string_lossy());
    let folder = path.and_then(std::path::Path::parent);
    let status = match (error, folder) {
        (Some(error), _) => text(error).classes(&["note", "error"]),
        (None, Some(folder)) => text(&format!("In {}", folder.display())).class("note"),
        (None, None) if m.has_set() => text("In place of these").class("note"),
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
        text(name.as_deref().unwrap_or("A picture of your own")),
        status,
        crate::pages::wide_field(field),
        buttons,
    ])
    .spacing(8)
    .key("about")
    .hexpand(true);
    let parts = preview.into_iter().chain([about]);
    let parts = w::box_(Orientation::Horizontal, parts);
    let parts = parts.spacing(20).halign(Align::Fill).class("setting");
    group("Wallpaper", [sets(m), parts])
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{
        ColorDialogC, ColorScheme, hex_to_packed, hex_to_rgba, packed_to_hex, rgba_to_hex, view,
    };
    use icedtea_ui::anim::{Clock, ManualClock};
    use icedtea_ui::css::cascade::CompiledSheet;
    use icedtea_ui::icons::IconTheme;
    use icedtea_ui::text::FontDatabase;
    use icedtea_ui::view::App;

    /// The frame of what `view` draws is as wide on all four sides, wherever that is: it is looked
    /// at `inside` px from its left and its top edge.
    pub(crate) fn has_an_even_frame(view: &icedtea_ui::view::View<crate::app::Msg>, inside: f32) {
        use icedtea_ui::scale::{Scale, scale_canvas, with_painting};
        use icedtea_ui::view::{Prop, PropName};
        let Some(Prop::Draw(draw)) = view.props.get(PropName::DrawFn) else {
            panic!("it draws");
        };
        let size = |name| view.props.int(name, 0) as f32;
        let (width, height) = (size(PropName::WidthRequest), size(PropName::HeightRequest));
        let sheet = CompiledSheet::compile(icedtea_registry_schema::ColorScheme::Dark.css());
        let env = icedtea_ui::css::computed::ResolveEnv::default();
        let mut fonts = FontDatabase::probe_only();
        let mut images = icedtea_ui::paint::ImageCache::new();
        let mut icons = IconTheme::with_name_and_roots("hicolor", Vec::new());
        let mut cx = icedtea_ui::paint::PaintCx {
            env: &env,
            colors: &sheet.colors,
            fonts: &mut fonts,
            images: &mut images,
            icons: &mut icons,
            text: None,
        };
        for scale in [150, 180, 192, 210, 240].map(Scale::from_120ths) {
            for step in 0..24_u8 {
                let at = 2.0 + f32::from(step) / 4.0;
                let side = ((width.max(height) + 12.0) * scale.factor()) as i32;
                let mut surface = skia_rs_safe::canvas::Surface::new_raster_n32_premul(side, side)
                    .expect("a surface");
                let rect = icedtea_ui::layout::Rect::new(at, at, width, height);
                with_painting(scale, || {
                    let mut canvas = surface.canvas();
                    scale_canvas(&mut canvas);
                    draw(&mut canvas, rect, &mut cx);
                });
                let middle = ((at + inside) * scale.factor()) as i32;
                let pixel = |x, y| surface.pixel_buffer().get_pixel(x, y);
                let across: Vec<_> = (0..side).map(|x| pixel(x, middle)).collect();
                let down: Vec<_> = (0..side).map(|y| pixel(middle, y)).collect();
                for line in [across, down] {
                    let parts: Vec<_> = line.chunk_by(|a, b| a == b).map(<[_]>::len).collect();
                    let thick = scale.thickness(1.0) as usize;
                    assert_eq!(parts.len(), 5, "around it, the frame and what is in it");
                    assert_eq!((parts[1], parts[3]), (thick, thick), "{scale:?} at {at}");
                }
            }
        }
    }

    // Mutation check: draw what is in the frame as another rectangle.
    #[test]
    fn a_swatch_has_an_even_frame() {
        has_an_even_frame(&super::swatch(hex_to_rgba("#ff0000")), 9.0);
    }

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
            "appearance_mode_light",
            "appearance_mode_dark",
            "appearance_title_bars_auto",
            "appearance_bar_position",
            "appearance_bar_position_when",
            "appearance_bar_height",
            "appearance_background",
            "appearance_foreground",
            "appearance_accent",
            "appearance_wallpaper_waves",
            "appearance_wallpaper_ice-cubes",
            "appearance_wallpaper_ripples",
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

    /// The colours that a mode itself has are in the picker, so a user who
    /// changed one has a way back from inside the app.
    ///
    /// Mutation check: offer `ColorDialogC::default_palette()` alone again
    /// (what the page did) and every assertion here fails: GTK's palette does
    /// not have them, and this page has no hex entry either.
    #[test]
    fn the_picker_offers_the_modes_own_colours_first_and_only_once() {
        use super::{picker_palette, rgba_to_hex};
        for scheme in ColorScheme::ALL {
            let palette = picker_palette(scheme);
            let hexes: Vec<String> = palette.iter().map(|(_, c)| rgba_to_hex(*c)).collect();
            let own = scheme.palette();
            let own = [own.background, own.foreground, own.accent];
            assert_eq!(hexes[..3], own, "the mode's own lead");
            for wanted in own {
                let times = hexes.iter().filter(|hex| **hex == wanted).count();
                assert_eq!(times, 1, "{wanted} is offered exactly once");
            }
            assert!(palette.len() > 3, "GTK's own palette is still there");
        }
    }

    /// Each colour of the palette has a name, and the one that there is is marked in it. One that
    /// is not in it is told of.
    // Mutation checks: mark none, or that of another slot; call them by their numbers; leave out
    // the note.
    #[test]
    fn the_palette_has_names_and_marks_the_colour_that_there_is() {
        use super::picker_palette;
        use crate::app::ColorSlot;
        use crate::pages::find::{by_id, ids_with};
        use icedtea_ui::view::{Prop, PropName};

        let palette = picker_palette(ColorScheme::Dark);
        let mut names: Vec<_> = palette.iter().map(|(name, _)| name.clone()).collect();
        let named = |hex: &str| {
            let mut all = palette.iter();
            let found = all.find(|(_, rgba)| *rgba == hex_to_rgba(hex));
            found.map(|(name, _)| name.as_str())
        };
        assert_eq!(named("#3584e4"), Some("Blue"));
        assert_eq!(named("#63452c"), Some("Very dark brown"));
        assert_eq!(named("#ffffff"), Some("White"));
        assert_eq!(named("#77767b"), Some("Dark grey 1"));
        assert_eq!(named("#000000"), Some("Black"));
        assert_eq!(names.len(), ColorDialogC::default_palette().len() + 3);
        names.sort();
        names.dedup();
        assert_eq!(names.len(), palette.len(), "each has its own");

        let (mut m, _workers) = crate::app::tests::test_model();
        m.model.working.appearance.palette.accent = "#3584E4".to_string();
        m.model.working.appearance.palette.background = "#123456".to_string();
        let marked = |m: &crate::app::SettingsModel| {
            let page = view(m);
            let ids = ids_with(&page, "appearance_swatch_").into_iter();
            let names = ids.filter_map(|id| {
                let swatch = by_id(&page, &id)?;
                let name = swatch.props.str(PropName::AccessibleName)?.to_string();
                let classes = swatch.props.get(PropName::Classes);
                let has_mark = matches!(classes, Some(Prop::Classes(all)) if all.iter().any(|it| &**it == "chosen"));
                assert_eq!(has_mark, name.ends_with(", selected"), "{name}");
                has_mark.then_some(name)
            });
            let names: Vec<_> = names.collect();
            (names, by_id(&page, "appearance_picker_current").is_some())
        };
        m.color_picker = Some(ColorSlot::Accent);
        assert_eq!(marked(&m), (vec!["Blue, selected".to_string()], false));
        m.color_picker = Some(ColorSlot::Background);
        assert_eq!(marked(&m), (Vec::new(), true));
    }

    /// The user's own accent colour stays to go back to when another is tried.
    // Mutation checks: leave out the saved one; have it twice.
    #[test]
    fn the_saved_accent_colour_is_there_until_another_is_saved() {
        use crate::pages::find::ids_with;
        let (mut m, _workers) = crate::app::tests::test_model();
        let own = |m: &crate::app::SettingsModel| {
            let mut dots = ids_with(&view(m), "appearance_accent_");
            dots.split_off(super::ACCENTS.len() + 1)
        };
        assert!(own(&m).is_empty());
        m.model.saved.appearance.palette.accent = "#123456".to_string();
        assert_eq!(own(&m), ["appearance_accent_123456"], "a preset is tried");
        m.model.working.appearance.palette.accent = "#123456".to_string();
        assert_eq!(own(&m), ["appearance_accent_123456"]);
        m.model.working.appearance.palette.accent = "#654321".to_string();
        let both = ["appearance_accent_123456", "appearance_accent_654321"];
        assert_eq!(own(&m), both);
    }

    /// The mode that is chosen is marked, and an accent colour of the list goes along with it, in
    /// the shade for that mode.
    // Mutation checks: mark the saved one; leave the accent as it is; mark no shade but that of
    // the mode.
    #[test]
    fn a_mode_is_marked_and_takes_the_accent_along() {
        use crate::app::{Msg, update};
        use crate::pages::find::{by_id, ids_with};
        use icedtea_ui::view::PropName;
        let selected = |m: &crate::app::SettingsModel| {
            let page = view(m);
            let ids = ["appearance_mode_", "appearance_accent_"].map(|it| ids_with(&page, it));
            let is_selected = |id: &String| {
                let view = by_id(&page, id).expect("it is there");
                let name = view.props.str(PropName::AccessibleName);
                name.is_some_and(|name| name.ends_with(", selected"))
            };
            ids.concat()
                .into_iter()
                .filter(is_selected)
                .collect::<Vec<_>>()
        };
        let (mut m, _workers) = crate::app::tests::test_model();
        let [light, dark] = ["appearance_mode_light", "appearance_mode_dark"];
        assert_eq!(selected(&m), [dark, "appearance_accent_6b9bd8"]);
        update(&mut m, Msg::ColorSchemeSelected(0));
        assert_eq!(selected(&m), [light, "appearance_accent_1f5fa8"]);
        update(&mut m, Msg::AccentPicked(hex_to_packed("#0f6e6a")));
        assert_eq!(selected(&m), [light, "appearance_accent_0f6e6a"]);
        update(&mut m, Msg::ColorSchemeSelected(1));
        assert_eq!(m.model.working.appearance.palette.accent, "#7fd6cc");
        assert_eq!(selected(&m), [dark, "appearance_accent_7fd6cc"]);
        // The user's own stays as it is, and so does one that is in the store for the other mode.
        update(&mut m, Msg::AccentPicked(hex_to_packed("#26a269")));
        update(&mut m, Msg::ColorSchemeSelected(0));
        assert_eq!(selected(&m), [light, "appearance_accent_26a269"]);
        m.model.working.appearance.palette.accent = "#CBA6F7".to_string();
        assert_eq!(selected(&m), [light, "appearance_accent_6b3fc0"]);
    }

    /// Title bars have the colours of the mode until others are picked, and again at a click.
    // Mutation checks: leave one of the two; have the button on always, or for one of them only.
    #[test]
    fn title_bars_go_back_to_following_the_mode() {
        use crate::app::{Msg, update};
        use crate::pages::find::by_id;
        use icedtea_registry_schema::theme::FOLLOWS_MODE;
        use icedtea_ui::view::PropName;
        let can_follow = |m: &crate::app::SettingsModel| {
            let page = view(m);
            let button = by_id(&page, "appearance_title_bars_auto").expect("the button");
            button.props.bool(PropName::Sensitive, true)
        };
        let (mut m, _workers) = crate::app::tests::test_model();
        assert!(!can_follow(&m));
        for pick in [Msg::BackgroundPicked, Msg::ForegroundPicked] {
            update(&mut m, pick(hex_to_packed("#26a269")));
            assert!(can_follow(&m));
            update(&mut m, Msg::TitleBarsFollowMode);
            let palette = &m.model.working.appearance.palette;
            assert_eq!(
                [&palette.background, &palette.foreground],
                [FOLLOWS_MODE; 2]
            );
            assert!(!can_follow(&m) && !m.is_dirty());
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
