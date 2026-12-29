//! The look of the desktop: a large clock, and in its place, once someone is there, who has locked
//! it, the field and what they have to know.
//!
//! Sizes are those of an output of a scale of 1; the pixels are as many as the output needs.

use std::rc::Rc;

use icedtea_ui::css::value::{FontFamily, FontStyle, GenericFamily, Keyword, LineHeight, Rgba};
use icedtea_ui::layout::Rect;
use icedtea_ui::paint::fill_paint;
use icedtea_ui::shm::skia_rgba_to_shm_argb;
use icedtea_ui::text::{Ellipsize, Fit, FontDatabase, TextLayout, TextStyle, WrapMode};
use skia_rs_safe::canvas::{Canvas, Surface};
use skia_rs_safe::paint::{Paint, Style};
use skia_rs_safe::path::{Path, PathBuilder};

use crate::calendar::Moment;
use crate::flow::{Flow, Notice, Wait};

/// The picture is darkened by this while the field is there.
pub const DIM: Color = Color([0x11; 3]);
pub const DIM_BY: f32 = 0.66;

/// How wide the field and all that is with it is.
pub const PANEL: i32 = 360;
const SILHOUETTE: f32 = 128.0;
const NAME_TOP: f32 = 146.0;
const NAME_HEIGHT: f32 = 40.0;
/// Where the field is in the panel.
const FIELD_TOP: f32 = 206.0;
const FIELD_HEIGHT: f32 = 40.0;
const EDGE: f32 = 2.0;
const BUTTON: f32 = 44.0;
const TEXT_TOP: f32 = 258.0;
const LINE: f32 = 22.0;
/// The most lines that one message takes.
const MOST_OF_ONE: usize = 4;
/// The most lines below the field.
const MOST_LINES: usize = 9;
pub const PANEL_HEIGHT: i32 = 460;

const DOT_RADIUS: f32 = 4.0;
const DOT_STEP: f32 = 14.0;
const MARGIN: f32 = 12.0;
const MOST_DOTS: usize = 21;

const TIME_SIZE: f32 = 112.0;
const TIME_HEIGHT: f32 = 118.0;
const DATE_SIZE: f32 = 32.0;
const DATE_HEIGHT: f32 = 42.0;
pub const CLOCK_HEIGHT: i32 = 160;

/// The most of a picture, which is more than the panel has at a scale of 16.
const MOST_PIXELS: i64 = 1 << 26;

const WHITE: Color = Color([255; 3]);

/// Red, green and blue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Color(pub [u8; 3]);

impl Color {
    fn paint(self) -> Paint {
        fill_paint(self.with(1.0))
    }

    fn with(self, alpha: f32) -> Rgba {
        let [r, g, b] = self.0.map(|part| f32::from(part) / 255.0);
        Rgba { r, g, b, a: alpha }
    }
}

/// What has a colour of the user's mode. All else is white on a picture that is dark enough.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Colors {
    pub field: Color,
    pub text: Color,
    pub hint: Color,
    pub button: Color,
    pub arrow: Color,
    /// These are on the dark picture in either mode: what is around the field, the same if the
    /// password was wrong, and what is behind the silhouette.
    pub edge: Color,
    pub wrong: Color,
    pub disc: Color,
}

impl Default for Colors {
    /// Those of a new user, until it is known.
    fn default() -> Self {
        Self {
            field: Color([0x1a; 3]),
            text: Color([0xf2; 3]),
            hint: Color([0xb0; 3]),
            button: Color([0x2f, 0x64, 0xa5]),
            arrow: WHITE,
            edge: Color([0x6b, 0x9b, 0xd8]),
            wrong: Color([0xff, 0x9a, 0x9a]),
            disc: Color([0x38; 3]),
        }
    }
}

/// What is in the field.
#[derive(Clone, PartialEq, Eq)]
enum Typed {
    /// So many characters.
    Dots(usize),
    /// An answer that may be seen, as PAM says.
    Text(String),
}

/// All that a picture of the panel depends on. How much was typed is nobody's business, so it has
/// no `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct Panel {
    typed: Typed,
    pub hint: String,
    is_wrong: bool,
    /// Each one, and whether it matters less.
    pub lines: Vec<(String, bool)>,
}

impl Panel {
    /// `layout` has the name of the keyboard's, if there are several.
    pub fn of(flow: &Flow, is_caps_lock_on: bool, layout: Option<&str>) -> Self {
        let prompt = flow.prompt();
        let typed = match flow.shown() {
            Some(text) => Typed::Text(text.to_string()),
            None => Typed::Dots(flow.dots().min(MOST_DOTS)),
        };
        let hint = match prompt {
            Some(prompt) => prompt.text.trim().trim_end_matches(':').to_string(),
            None => "Password".to_string(),
        };
        let mut lines = Vec::new();
        let mut say = |line: &str| lines.push((line.to_string(), false));
        match flow.notice() {
            Some(Notice::Wrong) => {
                say("That password is not right. Try again.");
                if flow.wrong() >= SEVERAL {
                    say("After several wrong tries the account may be locked for some minutes.");
                }
            }
            Some(Notice::Failed) => say("The password could not be checked."),
            Some(Notice::TypeIt) => say("Type your password."),
            Some(Notice::TypeAgain) => say("Type your password again."),
            Some(Notice::Full) => say("A password cannot be longer than that."),
            Some(Notice::Stuck) => {
                say("The password cannot be checked any more. Press Ctrl+Alt+Delete to log out.");
            }
            // PAM's own lines are below.
            Some(Notice::Barred) | None => {}
        }
        match flow.wait() {
            Wait::None => {}
            Wait::Short => say("Checking…"),
            Wait::Long => say("Still checking. Press Esc to cancel."),
        }
        // An empty field says so itself.
        let is_empty = flow.dots() == 0;
        if !is_empty && prompt.is_some_and(|prompt| !prompt.text.trim().is_empty()) {
            say(&hint);
        }
        // Before what may be long.
        if is_caps_lock_on {
            say("Caps Lock is on.");
        }
        for line in flow.lines() {
            say(line);
        }
        if let Some(layout) = layout {
            lines.push((format!("Keyboard: {layout}"), true));
        }
        Self {
            typed,
            hint,
            is_wrong: matches!(
                flow.notice(),
                Some(
                    Notice::Wrong | Notice::Failed | Notice::Barred | Notice::Full | Notice::Stuck
                )
            ),
            lines,
        }
    }
}

/// From this many wrong ones on, Fedora locks the account and does not say so.
const SEVERAL: u32 = 3;

/// A picture for a surface, as wl_shm's `argb8888` has it.
pub struct Image {
    /// Its size on the output.
    pub width: i32,
    pub height: i32,
    /// And in pixels.
    pub across: i32,
    pub down: i32,
    pub pixels: Vec<u8>,
}

/// Where the button that unlocks is on the panel.
pub fn is_button(x: f64, y: f64) -> bool {
    let (left, top) = (f64::from(PANEL) - f64::from(BUTTON), f64::from(FIELD_TOP));
    (left..f64::from(PANEL)).contains(&x) && (top..top + f64::from(FIELD_HEIGHT)).contains(&y)
}

/// Draws with the fonts of the system.
pub struct Face {
    fonts: FontDatabase,
    families: Rc<[FontFamily]>,
    pub colors: Colors,
    /// Who has locked it.
    pub name: String,
    /// There was an answer that may be seen, and the fonts still know its text.
    has_shown: bool,
}

impl Face {
    /// This reads files, and may take its time.
    pub fn new() -> Self {
        let families = vec![
            FontFamily::Named("Inter".into()),
            FontFamily::Named("Noto Sans".into()),
            FontFamily::Generic(GenericFamily::SansSerif),
        ];
        Self {
            fonts: FontDatabase::new(),
            families: families.into(),
            colors: Colors::default(),
            name: String::new(),
            has_shown: false,
        }
    }

    /// Forget an answer that was shown, as its question is over.
    pub fn forget(&mut self) {
        if std::mem::take(&mut self.has_shown) {
            self.fonts.clear_caches();
        }
    }

    fn style(&self, size: f32, weight: f32) -> TextStyle {
        TextStyle {
            families: Rc::clone(&self.families),
            weight,
            style: FontStyle::Normal,
            stretch: 100.0,
            size_px: size,
            letter_spacing_px: 0.0,
            features: Rc::from(Vec::new()),
            variations: Rc::from(Vec::new()),
            transform: Keyword::None,
            line_height: LineHeight::Normal,
        }
    }

    /// `text` in pixels of the output.
    fn lay_out(&mut self, text: &str, size: f32, weight: f32, fit: Fit) -> TextLayout {
        let style = self.style(size, weight);
        TextLayout::build_marked(text, &[], &style, &mut self.fonts, fit)
    }

    /// The time and the date, of an output of this `scale`.
    pub fn clock(&mut self, moment: &Moment, scale: f32) -> Option<Image> {
        let fit = in_one_line(None);
        let time = self.lay_out(&moment.time, TIME_SIZE * scale, 300.0, fit);
        let date = self.lay_out(&moment.date, DATE_SIZE * scale, 300.0, fit);
        let width = (time.size().0.max(date.size().0) / scale).ceil() as i32 + 2;
        paint(width, CLOCK_HEIGHT, scale, |canvas| {
            let middle = |text: &TextLayout, top: f32, height: f32| {
                (0.0, top * scale + (height * scale - text.size().1) / 2.0)
            };
            time.draw(canvas, middle(&time, 0.0, TIME_HEIGHT), WHITE.with(1.0));
            let at = middle(&date, TIME_HEIGHT, DATE_HEIGHT);
            date.draw(canvas, at, WHITE.with(1.0));
        })
    }

    pub fn panel(&mut self, panel: &Panel, scale: f32) -> Option<Image> {
        self.has_shown |= matches!(panel.typed, Typed::Text(_));
        let colors = self.colors;
        let width = PANEL as f32;
        let room = Some(width * scale);
        let name = std::mem::take(&mut self.name);
        let named = self.lay_out(&name, 32.0 * scale, 300.0, in_one_line(room));
        self.name = name;
        let inside = width - BUTTON - 2.0 * MARGIN;
        let (text, color, end) = match &panel.typed {
            Typed::Dots(0) => (panel.hint.as_str(), colors.hint, Ellipsize::End),
            Typed::Dots(_) => ("", colors.text, Ellipsize::End),
            Typed::Text(text) if text.is_empty() => {
                (panel.hint.as_str(), colors.hint, Ellipsize::End)
            }
            // What is typed last is what they look at.
            Typed::Text(text) => (text.as_str(), colors.text, Ellipsize::Start),
        };
        let fit = Fit {
            ellipsize: end,
            ..in_one_line(Some(inside * scale))
        };
        let text = self.lay_out(text, 15.0 * scale, 400.0, fit);
        let mut lines = Vec::new();
        let mut left = MOST_LINES;
        for (line, is_less) in &panel.lines {
            if left == 0 {
                break;
            }
            let fit = Fit {
                width: room,
                wrap: WrapMode::WordChar,
                ellipsize: Ellipsize::End,
                max_lines: Some(left.min(MOST_OF_ONE)),
            };
            for line in self.lines_of(line, fit, scale) {
                left -= 1;
                lines.push((line, *is_less));
            }
        }
        paint(PANEL, PANEL_HEIGHT, scale, |canvas| {
            silhouette(canvas, width, colors.disc, scale);
            let center = |text: &TextLayout| (width * scale - text.size().0) / 2.0;
            let down = |text: &TextLayout, top: f32, height: f32| {
                top * scale + (height * scale - text.size().1) / 2.0
            };
            let at = (center(&named), down(&named, NAME_TOP, NAME_HEIGHT));
            named.draw(canvas, at, WHITE.with(1.0));

            let at = |at: f32| (at * scale).round();
            // As wide on each side, wherever the field is.
            let thick = (EDGE * scale + 0.01).floor().max(1.0);
            let (top, bottom, end) = (at(FIELD_TOP), at(FIELD_TOP + FIELD_HEIGHT), at(width));
            // From the one to the other in pixels, and so far from the edges of the field.
            let mut fill = |left: f32, right: f32, inset: f32, color: Color| {
                let (top, height) = (top + inset, bottom - top - 2.0 * inset);
                let rect = Rect::new(left, top, right - left, height);
                canvas.draw_rect(&rect.to_skia(), &color.paint());
            };
            let edge = if panel.is_wrong {
                colors.wrong
            } else {
                colors.edge
            };
            fill(0.0, end, 0.0, edge);
            fill(thick, end - thick, thick, colors.field);
            let button = width - BUTTON;
            fill(at(button), end - thick, thick, colors.button);

            let at = (MARGIN * scale, down(&text, FIELD_TOP, FIELD_HEIGHT));
            text.draw(canvas, at, color.with(1.0));
            if let Typed::Dots(dots) = panel.typed {
                let mut all = PathBuilder::new();
                for dot in 0..dots {
                    let across = MARGIN + DOT_RADIUS + dot as f32 * DOT_STEP;
                    let middle = FIELD_TOP + FIELD_HEIGHT / 2.0;
                    circle(
                        &mut all,
                        (across * scale, middle * scale),
                        DOT_RADIUS * scale,
                    );
                }
                canvas.draw_path(&all.build(), &colors.text.paint());
            }
            arrow(canvas, button + (BUTTON - EDGE) / 2.0, colors.arrow, scale);

            for (number, (line, is_less)) in lines.iter().enumerate() {
                let top = TEXT_TOP + number as f32 * LINE;
                let alpha = if *is_less { 0.8 } else { 1.0 };
                line.draw(
                    canvas,
                    (center(line), down(line, top, LINE)),
                    WHITE.with(alpha),
                );
            }
        })
    }

    /// `text`, each of its lines by itself, so that each can be in the middle.
    fn lines_of(&mut self, text: &str, fit: Fit, scale: f32) -> Vec<TextLayout> {
        let size = 15.0 * scale;
        let whole = self.lay_out(text, size, 400.0, fit);
        let lines: Vec<String> = (0..whole.line_count())
            .map(|line| whole.display_line(line).trim().to_string())
            .collect();
        let alone = |line: &String| self.lay_out(line, size, 400.0, in_one_line(None));
        lines.iter().map(alone).collect()
    }
}

fn in_one_line(width: Option<f32>) -> Fit {
    Fit {
        width,
        wrap: WrapMode::None,
        ellipsize: if width.is_some() {
            Ellipsize::End
        } else {
            Ellipsize::None
        },
        max_lines: Some(1),
    }
}

/// `None` if there is no memory for it.
fn paint(width: i32, height: i32, scale: f32, draw: impl FnOnce(&mut Canvas<'_>)) -> Option<Image> {
    let pixels = |side: i32| ((side as f32 * scale).round() as i32).max(1);
    let (across, down) = (pixels(width), pixels(height));
    if i64::from(across) * i64::from(down) > MOST_PIXELS {
        return None;
    }
    let mut surface = Surface::new_raster_n32_premul(across, down)?;
    draw(&mut surface.canvas());
    let mut pixels = vec![0; surface.pixels().len()];
    skia_rgba_to_shm_argb(surface.pixels(), &mut pixels);
    Some(Image {
        width,
        height,
        across,
        down,
        pixels,
    })
}

/// Strokes `path`, whose lines are so wide.
fn stroke(canvas: &mut Canvas<'_>, path: &Path, color: Color, width: f32) {
    let mut paint = color.paint();
    paint.set_style(Style::Stroke);
    paint.set_stroke_width(width);
    canvas.draw_path(path, &paint);
}

/// The one of `PathBuilder` has a curve too few to be round.
fn circle(path: &mut PathBuilder, (x, y): (f32, f32), radius: f32) {
    let bend = radius * 0.552_285;
    path.move_to(x + radius, y);
    // From the right, by the bottom.
    for (a, b) in [(1.0, 0.0), (0.0, 1.0), (-1.0, 0.0), (0.0, -1.0)] {
        // The next one is a quarter on.
        let (c, d) = (-b, a);
        path.cubic_to(
            x + a * radius + c * bend,
            y + b * radius + d * bend,
            x + c * radius + a * bend,
            y + d * radius + b * bend,
            x + c * radius,
            y + d * radius,
        );
    }
    path.close();
}

fn silhouette(canvas: &mut Canvas<'_>, width: f32, color: Color, scale: f32) {
    let radius = SILHOUETTE / 2.0;
    let mut disc = PathBuilder::new();
    circle(
        &mut disc,
        (width / 2.0 * scale, radius * scale),
        radius * scale,
    );
    canvas.draw_path(&disc.build(), &color.paint());
    // On a square of 18 that is 64 wide.
    let unit = 64.0 / 18.0 * scale;
    let (left, top) = (
        width / 2.0 * scale - 9.0 * unit,
        radius * scale - 9.0 * unit,
    );
    let at = |x: f32, y: f32| (left + x * unit, top + y * unit);
    let mut person = PathBuilder::new();
    circle(&mut person, at(9.0, 6.0), 3.2 * unit);
    let [start, a, b, middle, c, d, end] = [
        at(2.8, 16.0),
        at(3.4, 12.0),
        at(5.8, 10.6),
        at(9.0, 10.6),
        at(12.2, 10.6),
        at(14.6, 12.0),
        at(15.2, 16.0),
    ];
    person.move_to(start.0, start.1);
    person.cubic_to(a.0, a.1, b.0, b.1, middle.0, middle.1);
    person.cubic_to(c.0, c.1, d.0, d.1, end.0, end.1);
    stroke(canvas, &person.build(), WHITE, unit);
}

fn arrow(canvas: &mut Canvas<'_>, middle: f32, color: Color, scale: f32) {
    // On a square of 18 that is 22 wide.
    let unit = 22.0 / 18.0 * scale;
    let left = middle * scale - 9.0 * unit;
    let top = (FIELD_TOP + FIELD_HEIGHT / 2.0) * scale - 9.0 * unit;
    let at = |x: f32, y: f32| (left + x * unit, top + y * unit);
    let mut path = PathBuilder::new();
    for line in [
        &[(3.0, 9.0), (15.0, 9.0)][..],
        &[(10.0, 4.0), (15.0, 9.0), (10.0, 14.0)],
    ] {
        for (number, (x, y)) in line.iter().enumerate() {
            let (x, y) = at(*x, *y);
            match number {
                0 => path.move_to(x, y),
                _ => path.line_to(x, y),
            };
        }
    }
    stroke(canvas, &path.build(), color, 1.4 * unit);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(image: &Image, x: i32, y: i32, scale: i32) -> [u8; 3] {
        let at = ((y * scale * image.across + x * scale) * 4) as usize;
        [image.pixels[at + 2], image.pixels[at + 1], image.pixels[at]]
    }

    fn a_panel() -> Panel {
        Panel {
            typed: Typed::Dots(0),
            hint: "Password".to_string(),
            is_wrong: false,
            lines: Vec::new(),
        }
    }

    /// The fonts keep the runs of text that they have shaped.
    // Mutation check: leave them there.
    #[test]
    fn an_answer_that_was_shown_is_forgotten() {
        let mut face = Face::new();
        let mut panel = Panel {
            typed: Typed::Dots(3),
            hint: String::new(),
            is_wrong: false,
            lines: vec![("a line".into(), false)],
        };
        assert!(face.panel(&panel, 1.0).is_some());
        let usual = face.fonts.shape_cache_len();
        face.forget();
        assert!(usual > 0 && face.fonts.shape_cache_len() == usual);
        panel.typed = Typed::Text("shown".into());
        assert!(face.panel(&panel, 1.0).is_some());
        assert!(face.fonts.shape_cache_len() > usual);
        face.forget();
        assert_eq!(face.fonts.shape_cache_len(), 0);
    }

    // Mutation checks: leave out the edge of a wrong one, the dots, or the scale.
    #[test]
    fn a_panel_shows_the_field_as_it_is_at_any_scale() {
        let mut face = Face::new();
        let colors = face.colors;
        for scale in [1, 2] {
            let mut panel = a_panel();
            let image = face.panel(&panel, scale as f32).expect("a picture");
            assert_eq!(
                (image.across, image.down),
                (PANEL * scale, PANEL_HEIGHT * scale)
            );
            assert_eq!(pixel(&image, 200, 210, scale), colors.field.0);
            assert_eq!(pixel(&image, 200, 206, scale), colors.edge.0);
            assert_eq!(pixel(&image, 330, 212, scale), colors.button.0);
            panel.is_wrong = true;
            panel.typed = Typed::Dots(MOST_DOTS);
            let image = face.panel(&panel, scale as f32).expect("a picture");
            assert_eq!(pixel(&image, 200, 206, scale), colors.wrong.0);
            let middle = FIELD_TOP as i32 + FIELD_HEIGHT as i32 / 2;
            let last = (MARGIN + DOT_RADIUS) as i32 + 14 * (MOST_DOTS as i32 - 1);
            for x in [(MARGIN + DOT_RADIUS) as i32, last] {
                assert_eq!(pixel(&image, x, middle, scale), colors.text.0, "{x}");
            }
            assert!(last < PANEL - BUTTON as i32);
        }
    }

    /// The frame of the field is as wide on each side, and as wide by the button.
    // Mutation check: round the edges of what is in it by themselves.
    #[test]
    fn the_frame_of_the_field_is_even() {
        let mut face = Face::new();
        let colors = face.colors;
        let panel = Panel {
            hint: String::new(),
            ..a_panel()
        };
        for (scale, thick) in [(1.0, 2), (1.25, 2), (1.5, 3), (1.6, 3), (1.75, 3), (2.0, 4)] {
            let image = face.panel(&panel, scale).expect("a picture");
            let at = |x: i32, y: i32| pixel(&image, x, y, 1);
            let px = |at: f32| (at * scale) as i32;
            let edges = |line: Vec<[u8; 3]>| {
                let runs = line.chunk_by(|a, b| a == b);
                let edges = runs.filter(|run| run[0] == colors.edge.0);
                edges.map(<[_]>::len).collect::<Vec<_>>()
            };
            let middle = px(FIELD_TOP + 6.0);
            let across = (0..image.across).map(|x| at(x, middle)).collect();
            assert_eq!(edges(across), [thick; 2], "{scale}");
            for x in [100.0, 330.0] {
                let rows = px(FIELD_TOP - 5.0)..px(FIELD_TOP + FIELD_HEIGHT + 5.0);
                let down = rows.map(|y| at(px(x), y)).collect();
                assert_eq!(edges(down), [thick; 2], "{scale} at {x}");
            }
        }
    }

    /// Whatever PAM has to say, all of it is on the panel, and none of it is over the edge.
    #[test]
    fn long_lines_end_on_the_panel() {
        let mut face = Face::new();
        let mut panel = a_panel();
        panel.lines = vec![("many words ".repeat(20), false); 12];
        let image = face.panel(&panel, 1.0).expect("a picture");
        let has_ink = |rows: std::ops::Range<i32>| {
            let row = |y: i32| (0..PANEL).any(|x| pixel(&image, x, y, 1) != [0; 3]);
            rows.into_iter().any(row)
        };
        let end = TEXT_TOP as i32 + MOST_LINES as i32 * LINE as i32;
        assert!(end < PANEL_HEIGHT);
        assert!(has_ink(end - LINE as i32..end), "control");
        assert!(!has_ink(end + 4..PANEL_HEIGHT));
        assert!(face.panel(&a_panel(), 1e9).is_none());
    }

    #[test]
    fn the_button_is_where_it_is_drawn() {
        assert!(is_button(320.0, 210.0) && is_button(359.0, 245.0));
        for (x, y) in [
            (300.0, 220.0),
            (330.0, 200.0),
            (330.0, 250.0),
            (361.0, 220.0),
        ] {
            assert!(!is_button(x, y), "{x} {y}");
        }
    }
}
