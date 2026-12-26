//! The light and the dark mode: which colours there are, by what they are for.
//!
//! Each mode is a CSS file of `@define-color` tokens, which goes under the sheet of a program
//! that is drawn by the toolkit. The compositor draws the title bars and reads no CSS: it has
//! the colours of them as values ([`Palette::shown`]).

use serde::{Deserialize, Serialize};

use crate::Palette;

/// Whether the desktop is light or dark.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ColorScheme {
    Light,
    #[default]
    Dark,
}

/// What a colour of the palette is for as long as the user has not chosen any: the one that the
/// mode has.
pub const FOLLOWS_MODE: &str = "auto";

/// What the palette was until there were modes, `background`, `foreground` and `accent`. An old
/// store has them written out, whether or not anybody ever looked at them, so nobody has chosen
/// them.
const OLD_DEFAULTS: [&str; 3] = ["#1e1e2e", "#cdd6f4", "#89b4fa"];

/// The surfaces that `accent` is seen on.
const MARKED: [&str; 7] = [
    "bar_bg",
    "window_bg",
    "raised_bg",
    "field_bg",
    "control_bg",
    "control_hover_bg",
    "control_active_bg",
];

/// The least contrast of a text and of a mark, which is what WCAG asks for.
pub const TEXT_CONTRAST: f64 = 4.5;
pub const MARK_CONTRAST: f64 = 3.0;

impl ColorScheme {
    pub const ALL: [ColorScheme; 2] = [ColorScheme::Light, ColorScheme::Dark];

    /// As it is in the registry.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            ColorScheme::Light => "light",
            ColorScheme::Dark => "dark",
        }
    }

    #[must_use]
    pub fn from_name(name: &str) -> Option<ColorScheme> {
        ColorScheme::ALL.into_iter().find(|it| it.name() == name)
    }

    const fn other(self) -> ColorScheme {
        match self {
            ColorScheme::Light => ColorScheme::Dark,
            ColorScheme::Dark => ColorScheme::Light,
        }
    }

    /// The tokens of the mode, as CSS.
    #[must_use]
    pub const fn css(self) -> &'static str {
        match self {
            ColorScheme::Light => include_str!("../theme/light.css"),
            ColorScheme::Dark => include_str!("../theme/dark.css"),
        }
    }

    /// The colour that is written for `token` there.
    ///
    /// # Panics
    ///
    /// If there is no such token, which is a fault of this program.
    #[must_use]
    pub fn token(self, token: &str) -> &'static str {
        let define = |line: &'static str| {
            let (name, value) = line.strip_prefix("@define-color ")?.split_once(' ')?;
            (name == token).then(|| value.trim_end_matches(';'))
        };
        let found = self.css().lines().find_map(define);
        found.unwrap_or_else(|| panic!("no token {token} in the {} mode", self.name()))
    }

    /// The colours of the mode that are not grey: what stands out, and errors.
    #[must_use]
    pub fn hues(self) -> Vec<[u8; 3]> {
        let names = [
            "accent",
            "accent_bg",
            "accent_hover_bg",
            "accent_fg",
            "error_text",
            "error_bg",
            "error_fg",
            "attention",
        ];
        names
            .into_iter()
            .filter_map(|name| channels(self.token(name)))
            .collect()
    }

    /// The palette of the mode itself.
    #[must_use]
    pub fn palette(self) -> Palette {
        let [background, foreground, accent] =
            ["title_bg", "title_fg", "accent"].map(|token| self.token(token).to_string());
        Palette {
            background,
            foreground,
            accent,
        }
    }

    /// The tokens for a user with this `palette`, whose accent, if chosen, is that of everything:
    /// lighter or darker where it could not be seen on the mode's surfaces.
    #[must_use]
    pub fn css_with(self, palette: &Palette) -> String {
        let own = chosen(&palette.accent, 2);
        let Some(own) = own else {
            return self.css().to_string();
        };
        let surfaces = MARKED.map(|token| channels(self.token(token)).unwrap_or_default());
        let end = match self {
            ColorScheme::Light => [0; 3],
            ColorScheme::Dark => [255; 3],
        };
        let mark = towards(own, end, |color| {
            surfaces
                .iter()
                .all(|surface| contrast(color, *surface) >= MARK_CONTRAST)
        });
        // It has text on it, in white or black.
        let on = |color| match contrast([255; 3], color) >= contrast([0; 3], color) {
            true => [255; 3],
            false => [0; 3],
        };
        let hover = mix(own, on(own).map(|c| 255 - c), 0.12);
        format!(
            "{}\n@define-color accent {};\n@define-color accent_bg {};\n\
             @define-color accent_hover_bg {};\n@define-color accent_fg {};\n",
            self.css(),
            hex(mark),
            hex(own),
            hex(hover),
            hex(on(own)),
        )
    }
}

impl Default for Palette {
    fn default() -> Self {
        Palette {
            background: FOLLOWS_MODE.into(),
            foreground: FOLLOWS_MODE.into(),
            accent: FOLLOWS_MODE.into(),
        }
    }
}

impl Palette {
    /// The colours that title bars have in `mode`: those the user has chosen, and for the others
    /// those of the mode. Where a text could not be read on a background that the user has chosen,
    /// or the other way round, it is the one of the other mode, if that is better.
    #[must_use]
    pub fn shown(&self, mode: ColorScheme) -> Palette {
        let (built_in, other) = (mode.palette(), mode.other().palette());
        let beside = |own: [u8; 3], ours: String, theirs: String| {
            let to = |color: &str| channels(color).map_or(0.0, |color| contrast(own, color));
            match to(&ours) < TEXT_CONTRAST && to(&theirs) > to(&ours) {
                true => theirs,
                false => ours,
            }
        };
        let (background, foreground) =
            match (chosen(&self.background, 0), chosen(&self.foreground, 1)) {
                (Some(own), None) => (hex(own), beside(own, built_in.foreground, other.foreground)),
                (None, Some(own)) => (beside(own, built_in.background, other.background), hex(own)),
                (Some(background), Some(foreground)) => (hex(background), hex(foreground)),
                (None, None) => (built_in.background, built_in.foreground),
            };
        Palette {
            background,
            foreground,
            accent: chosen(&self.accent, 2).map_or(built_in.accent, hex),
        }
    }
}

/// `color`, if the user has chosen it and it is one. `slot` is its place in [`OLD_DEFAULTS`].
fn chosen(color: &str, slot: usize) -> Option<[u8; 3]> {
    let is_ours = color.eq_ignore_ascii_case(OLD_DEFAULTS[slot]);
    channels(color).filter(|_| !is_ours)
}

/// The channels of a `#rrggbb`, or of the `#rgb` that is short for it.
#[must_use]
pub fn channels(color: &str) -> Option<[u8; 3]> {
    let digits = color.strip_prefix('#')?;
    if !digits.bytes().all(|digit| digit.is_ascii_hexdigit()) {
        return None;
    }
    let value = u32::from_str_radix(digits, 16).ok()?;
    match digits.len() {
        6 => {
            let [_, r, g, b] = value.to_be_bytes();
            Some([r, g, b])
        }
        3 => Some([8, 4, 0].map(|shift| ((value >> shift) & 0xf) as u8 * 0x11)),
        _ => None,
    }
}

fn hex([r, g, b]: [u8; 3]) -> String {
    format!("#{r:02x}{g:02x}{b:02x}")
}

/// WCAG's contrast ratio of two opaque colours.
#[must_use]
pub fn contrast(a: [u8; 3], b: [u8; 3]) -> f64 {
    let luminance = |color: [u8; 3]| {
        let [r, g, b] = color.map(|channel| {
            let channel = f64::from(channel) / 255.0;
            if channel <= 0.04045 {
                channel / 12.92
            } else {
                ((channel + 0.055) / 1.055).powf(2.4)
            }
        });
        0.2126 * r + 0.7152 * g + 0.0722 * b
    };
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

fn mix(from: [u8; 3], to: [u8; 3], share: f64) -> [u8; 3] {
    std::array::from_fn(|i| {
        (f64::from(from[i]) * (1.0 - share) + f64::from(to[i]) * share).round() as u8
    })
}

/// The first colour on the way from `color` to `end` that will `do_`.
fn towards(color: [u8; 3], end: [u8; 3], do_: impl Fn([u8; 3]) -> bool) -> [u8; 3] {
    let steps = (0..=20).map(|step| mix(color, end, f64::from(step) / 20.0));
    steps.into_iter().find(|it| do_(*it)).unwrap_or(end)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(mode: ColorScheme) -> Vec<&'static str> {
        let lines = mode.css().lines();
        let named = lines.filter_map(|line| line.strip_prefix("@define-color "));
        named.filter_map(|it| Some(it.split_once(' ')?.0)).collect()
    }

    /// A theme is a file with the same tokens, and no rules.
    // Mutation check: leave a token out of one of them; add a rule.
    #[test]
    fn both_modes_have_the_same_tokens_and_nothing_else() {
        let [light, dark] = ColorScheme::ALL.map(names);
        assert_eq!(light, dark);
        for mode in ColorScheme::ALL {
            assert!(!mode.css().contains('{'), "{mode:?}");
            assert_eq!(ColorScheme::from_name(mode.name()), Some(mode));
        }
    }

    /// Only the accent and what warns have a hue, in either mode.
    // Mutation check: make `window_bg` #1e1e2e.
    #[test]
    fn surfaces_lines_and_texts_are_neutral() {
        const HUED: [&str; 7] = [
            "accent",
            "accent_bg",
            "accent_hover_bg",
            "error_text",
            "error_bg",
            "attention",
            // White or black, but a theme may do as it likes.
            "accent_fg",
        ];
        for mode in ColorScheme::ALL {
            for name in names(mode) {
                let value = mode.token(name);
                let of = match value.strip_prefix("rgba(") {
                    Some(rest) => {
                        let parts: Vec<u8> =
                            rest.split(", ").map_while(|c| c.parse().ok()).collect();
                        [parts[0], parts[1], parts[2]]
                    }
                    None => channels(value).expect(value),
                };
                let is_neutral = of[0] == of[1] && of[1] == of[2];
                assert!(
                    is_neutral || HUED.contains(&name),
                    "{mode:?} {name}: {value}"
                );
            }
        }
    }

    /// What cannot be used now need not be read, but it can.
    // Mutation check: make the dark `text_disabled` #5a5a5a.
    #[test]
    fn what_is_disabled_is_still_to_be_seen() {
        for mode in ColorScheme::ALL {
            for surface in ["bar_bg", "window_bg", "raised_bg", "field_bg"] {
                let [text, on] = ["text_disabled", surface].map(|name| channels(mode.token(name)));
                let ratio = contrast(text.unwrap(), on.unwrap());
                assert!(ratio >= MARK_CONTRAST, "{mode:?} on {surface}: {ratio}");
            }
        }
    }

    /// Title bars can be read with and without the focus, which takes 40% of the text away.
    // Mutation check: make the light `title_fg` #333333.
    #[test]
    fn a_title_can_be_read_in_both_modes() {
        for mode in ColorScheme::ALL {
            let palette = Palette::default().shown(mode);
            let back = channels(&palette.background).unwrap();
            let text = channels(&palette.foreground).unwrap();
            for text in [text, mix(text, back, 0.4)] {
                let ratio = contrast(text, back);
                assert!(ratio >= TEXT_CONTRAST, "{mode:?}: {ratio}");
            }
        }
    }

    /// The colours of an old store are nobody's choice, any other is, and stays.
    // Mutation check: leave the old defaults out of `chosen`; do not look at the contrast.
    #[test]
    fn a_colour_that_was_chosen_stays_in_both_modes() {
        let old = |i: usize| OLD_DEFAULTS[i].to_string();
        let old = Palette {
            background: old(0),
            foreground: old(1),
            accent: old(2),
        };
        for mode in ColorScheme::ALL {
            for palette in [old.clone(), Palette::default()] {
                assert_eq!(palette.shown(mode), mode.palette());
                assert_eq!(mode.css_with(&palette), mode.css());
            }
            let own = Palette {
                background: "#400000".into(),
                accent: "#00aa55".into(),
                ..Palette::default()
            };
            let shown = own.shown(mode);
            assert_eq!([&*shown.background, &*shown.accent], ["#400000", "#00aa55"]);
            // Light on dark, whatever the mode.
            assert_eq!(shown.foreground, ColorScheme::Dark.token("title_fg"));
            let own = Palette {
                foreground: "#222222".into(),
                ..Palette::default()
            };
            assert_eq!(
                own.shown(mode).background,
                ColorScheme::Light.token("title_bg")
            );
        }
    }

    /// What is no colour is not taken for one, and the title bars get what everybody can read.
    // Mutation checks: do not read the short form; have `chosen` take whatever is there.
    #[test]
    fn what_cannot_be_read_is_no_choice() {
        for mode in ColorScheme::ALL {
            let of = |color: &str| {
                let own = Palette {
                    background: color.into(),
                    foreground: color.into(),
                    accent: color.into(),
                };
                (own.shown(mode), mode.css_with(&own))
            };
            for color in [
                "red",
                "",
                "#",
                "#12",
                "#+12345",
                "#12345678",
                "#ggg",
                "abcdef",
            ] {
                assert_eq!(of(color), (mode.palette(), mode.css().into()), "{color}");
            }
            assert_eq!(of("#ABC"), of("#aabbcc"));
            assert_eq!(of("#ABC").0.accent, "#aabbcc");
        }
    }

    /// An accent of the user's can be seen on every surface, and read on.
    // Mutation checks: have `css_with` take the accent as it is; leave a surface out of what it
    // looks at.
    #[test]
    fn an_own_accent_can_be_seen_in_both_modes() {
        for mode in ColorScheme::ALL {
            for own in [
                "#000000", "#ffffff", "#808080", "#ffee00", "#3300ff", "#00aa55",
            ] {
                let palette = Palette {
                    accent: own.into(),
                    ..Palette::default()
                };
                let css = mode.css_with(&palette);
                let last = |token: &str| {
                    let start = format!("@define-color {token} ");
                    let mut found = css.lines().filter_map(|line| line.strip_prefix(&*start));
                    let found = found.next_back().expect(token).trim_end_matches(';');
                    channels(found).expect(token)
                };
                for surface in [
                    "bar_bg",
                    "window_bg",
                    "raised_bg",
                    "field_bg",
                    "control_bg",
                    "control_hover_bg",
                    "control_active_bg",
                ] {
                    let ratio = contrast(last("accent"), last(surface));
                    assert!(ratio >= MARK_CONTRAST, "{own} on {surface}: {ratio}");
                }
                assert_eq!(hex(last("accent_bg")), own);
                for under in ["accent_bg", "accent_hover_bg"] {
                    let ratio = contrast(last("accent_fg"), last(under));
                    assert!(ratio >= TEXT_CONTRAST, "{own} {under}: {ratio}");
                }
            }
        }
    }
}
