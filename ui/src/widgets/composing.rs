//! A text with a word in it that an input method has not finished.

use std::ops::Range;

use crate::css::computed::ComputedStyle;
use crate::paint::PaintCx;
use crate::text::{TextLayout, TextStyle, WrapMode};
use crate::text_input::Preedit;

/// What a text is laid out for.
#[derive(Clone, PartialEq)]
pub(crate) struct Room {
    pub style: TextStyle,
    pub width: Option<f32>,
    pub wrap: WrapMode,
}

/// A word that is being composed, and where it is in the text that is shown.
pub(crate) struct Word {
    at: Range<usize>,
    /// How many bytes of the text it stands for.
    replaces: usize,
    /// Where the input method has the caret, if there is to be one.
    caret: Option<usize>,
    /// What of it the input method has marked.
    marked: Range<usize>,
}

impl Word {
    /// That of `preedit` in the place of what is at `replaced`, with `shown` telling where an
    /// offset in it is in what is shown of it.
    pub fn new(preedit: &Preedit, replaced: &Range<usize>, shown: impl Fn(usize) -> usize) -> Self {
        let at = |offset| replaced.start + shown(offset);
        let marked = preedit.marked();
        Word {
            at: at(0)..at(preedit.text.len()),
            replaces: replaced.len(),
            caret: preedit.caret().map(at),
            marked: at(marked.start)..at(marked.end),
        }
    }
}

/// A text as it is shown while a word is composed in it: as if that stood there, and what is
/// selected, which it replaces, did not. The text itself has nothing of it.
pub(crate) struct Composing {
    pub layout: TextLayout,
    room: Room,
    word: Word,
    /// Whether it is to be wiped.
    pub is_secret: bool,
}

impl Composing {
    /// `text`, which has the `word` in it. Made by `lay_out`, unless it is what `last` has.
    pub fn new(
        last: Option<Self>,
        text: &str,
        word: Word,
        (room, is_secret): (Room, bool),
        lay_out: impl FnOnce() -> TextLayout,
    ) -> Self {
        let same = last.filter(|last| {
            let is_same = last.layout.text() == text && last.room == room;
            is_same && !last.layout.is_waiting()
        });
        if let Some(mut same) = same {
            (same.word, same.is_secret) = (word, is_secret);
            return same;
        }
        Composing {
            layout: lay_out(),
            room,
            word,
            is_secret,
        }
    }

    /// Where in the text that is what is at `shown` of the layout: of the word, where that goes.
    pub fn in_text(&self, shown: usize) -> usize {
        if shown <= self.word.at.start {
            shown
        } else if shown <= self.word.at.end {
            self.word.at.start
        } else {
            shown - self.word.at.len() + self.word.replaces
        }
    }

    /// Where the word is seen, if it is on one line: from where on, how wide it is, and how far into
    /// it the caret is, which one from right to left has at its right to begin with.
    fn seen(&self) -> Option<(f32, f32, Option<f32>)> {
        let at = &self.word.at;
        if at.is_empty() || self.layout.line_of(at.start) != self.layout.line_of(at.end) {
            return None;
        }
        let rects = self.layout.shown_rects(at.clone());
        let from = rects.first()?.x;
        let wide = rects.last()?.right() - from;
        let x = |letter| Some(self.layout.shown_rects(letter).first()?.x);
        let is_turned = x(at.start..at.start + 1)? > x(at.end - 1..at.end)?;
        let begins = self.layout.caret_rect(at.start).x;
        let shift = self.word.caret.map(|caret| {
            let shift = self.layout.caret_rect(caret).x - begins;
            if is_turned { wide - shift } else { shift }
        });
        Some((from, wide, shift))
    }

    /// Where the caret is on its line, if there is to be one.
    pub fn caret(&self) -> Option<crate::layout::Rect> {
        let mut caret = self.layout.caret_rect(self.word.caret?);
        if let Some((from, _, Some(shift))) = self.seen() {
            caret.x = from + shift;
        }
        Some(caret)
    }

    /// How far to move the line to the left for the word to be in the `width` that is shown, or if
    /// that is too wide what is before the caret, from where it `rests`.
    pub fn scroll_for(&self, rests: f32, width: f32) -> f32 {
        let place = match self.seen() {
            Some((from, wide, shift)) => (from, wide, shift.unwrap_or(0.0)),
            None => {
                let start = || self.layout.caret_rect(self.word.at.start);
                (self.caret().unwrap_or_else(start).x, 0.0, 0.0)
            }
        };
        scroll_for(rests, self.layout.size().0, place, width)
    }

    /// Paint it from `at` on, with a line below the word.
    pub fn draw(
        &self,
        canvas: &mut skia_rs_safe::canvas::Canvas<'_>,
        at: (f32, f32),
        style: &ComputedStyle,
        cx: &PaintCx<'_>,
    ) {
        for rect in self.layout.shown_rects(self.word.marked.clone()) {
            let (x, y) = (at.0 + rect.x, at.1 + rect.y);
            let placed = crate::layout::Rect::new(x, y, rect.width, rect.height);
            let paint = crate::widgets::edit::selection_paint(style, cx);
            crate::scale::draw_rect(canvas, &placed, &paint);
        }
        self.layout.draw(canvas, at, style.color());
        self.layout
            .draw_underline(canvas, at, style.color(), self.word.at.clone());
    }
}

impl Drop for Composing {
    fn drop(&mut self) {
        if self.is_secret {
            self.layout.wipe();
        }
    }
}

/// How far a line that is `long` is moved to the left, from where it `rests`, for what is `wide` and
/// at `start` to be in the `width` that is shown; or if that is too wide what is before the caret,
/// `shift` into it.
pub(crate) fn scroll_for(
    rests: f32,
    long: f32,
    (start, wide, shift): (f32, f32, f32),
    width: f32,
) -> f32 {
    let longest = (long.max(start + wide) - width).max(0.0);
    let whole = (start + wide - width).min(start);
    let least = whole.max(start + shift - width).max(0.0);
    rests.clamp(least, start.max(least)).min(longest)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::time::Duration;

    use xkbcommon::xkb::{self, keysyms};

    use crate::layout::Align;
    use crate::scale::Scale;
    use crate::text::{FontDatabase, WrapMode};
    use crate::view::app::{App, Frames, ScriptStep};
    use crate::view::builders as w;
    use crate::view::{Cmd, View};
    use crate::widgets::text_view::TextViewExt as _;
    use crate::widgets::types::Orientation;
    use crate::window::keyboard::{KeyEvent, Mods};
    use crate::window::{InputEvent, SurfaceTarget, layer::BTN_LEFT};

    const SIZE: (u32, u32) = (200, 120);
    /// Nothing but letters. No part of `m` is a line as wide as it is.
    const SHEET: &str = "* { min-height: 0; padding: 0; border: none; outline: none; \
        box-shadow: none; background: #fff; color: #000; font-size: 20px; } \
        .below { background: #f00; } .bare { background: none; }";

    type Field = fn(&str) -> View<String>;
    const ENTRY: Field = |text| w::entry(text).on_change(str::to_owned);
    const SEARCH: Field = |text| w::search_entry(text).on_change(str::to_owned);
    const PASSWORD: Field = |text| w::password_entry(text).on_change(str::to_owned);
    const VIEW: Field = |text| w::text_view(text).on_change(str::to_owned);
    const WRAPPED: Field = |text| VIEW(text).wrap_mode(WrapMode::Word);
    const LABEL: Field = |text| w::editable_label(text).on_change(str::to_owned);

    #[derive(Clone, Copy)]
    enum Do {
        Key(u32),
        Shift(u32),
        /// Composed, with no caret.
        Compose(&'static str),
        /// With the caret at an offset.
        ComposeAt(&'static str, i32),
        Click(f64, f64),
    }
    const LEFT: Do = Do::Key(keysyms::KEY_Left);
    const END: Do = Do::Key(keysyms::KEY_End);
    const TAB: Do = Do::Key(keysyms::KEY_Tab);

    /// What the app is told, and how it looks after each.
    fn play(field: Field, text: &'static str, scale: f64, all: &[Do]) -> (Vec<String>, Picture) {
        let told: Rc<RefCell<Vec<String>>> = Rc::default();
        let sink = told.clone();
        let enter = InputEvent::KeyboardEnter {
            serial: 1,
            target: SurfaceTarget::Window,
        };
        let scale_to = Scale::from_120ths((scale * 120.0) as u32);
        let mut steps = vec![
            ScriptStep::Output(SIZE, scale_to),
            ScriptStep::Event(enter),
            ScriptStep::Capture,
        ];
        for one in all {
            let key = |sym: u32, mods| {
                let keysym = xkb::Keysym::from(sym);
                let event = KeyEvent {
                    keycode: 0,
                    keysym,
                    base: keysym,
                    utf8: u8::try_from(sym).ok().map(|it| char::from(it).to_string()),
                    mods,
                    consumed: Mods::empty(),
                    pressed: true,
                    repeat: false,
                    serial: 2,
                    time_ms: 0,
                };
                vec![InputEvent::Key(event)]
            };
            let events = match *one {
                Do::Key(sym) => key(sym, Mods::empty()),
                Do::Shift(sym) => key(sym, Mods::SHIFT),
                Do::Compose(text) => vec![InputEvent::ImePreedit {
                    text: text.into(),
                    cursor_begin: -1,
                    cursor_end: -1,
                }],
                Do::ComposeAt(text, at) => vec![InputEvent::ImePreedit {
                    text: text.into(),
                    cursor_begin: at,
                    cursor_end: at,
                }],
                Do::Click(x, y) => {
                    let to = InputEvent::PointerMotion { x, y, time_ms: 0 };
                    let button = |pressed| InputEvent::PointerButton {
                        button: BTN_LEFT,
                        pressed,
                        serial: 3,
                        time_ms: 0,
                    };
                    vec![to, button(true), button(false)]
                }
            };
            steps.extend(events.into_iter().map(ScriptStep::Event));
            steps.push(ScriptStep::Advance(Duration::from_millis(300)));
            steps.push(ScriptStep::Capture);
        }
        let update = move |(): &mut (), text: String| {
            sink.borrow_mut().push(text);
            Cmd::None
        };
        let view = move |(): &()| {
            let below = w::box_(Orientation::Vertical, []).class("below");
            // In a row it is no wider than there is room for.
            let row = w::box_(Orientation::Horizontal, [field(text).hexpand(true)]);
            let below = below.height_request(10).width_request(SIZE.0.cast_signed());
            let all = [row.halign(Align::Fill), below];
            w::box_(Orientation::Vertical, all).valign(Align::Start)
        };
        let frames = App::new((), update, view)
            .with_sheet(crate::css::cascade::CompiledSheet::compile(SHEET))
            .with_fonts(FontDatabase::new())
            .with_icons(crate::icons::IconTheme::with_name_and_roots(
                "hicolor",
                vec![],
            ))
            .run_offscreen(SIZE, Rc::new(crate::anim::ManualClock::new()), steps)
            .expect("the offscreen loop runs");
        let told = told.borrow().clone();
        let size = |of: u32| (f64::from(of) * scale).floor() as u32;
        let size = (size(SIZE.0), size(SIZE.1));
        (told, Picture { frames, size })
    }

    struct Picture {
        frames: Frames,
        size: (u32, u32),
    }

    impl Picture {
        /// Where one is another than `other`, by lines.
        fn differs(&self, frame: usize, other: &Picture, at: usize) -> Vec<(u32, u32)> {
            let all = (0..self.size.1).flat_map(|y| (0..self.size.0).map(move |x| (x, y)));
            let is_other = |&(x, y): &(u32, u32)| {
                let one = self.frames.pixel(frame, x, y);
                one.expect("a pixel") != other.frames.pixel(at, x, y).expect("a pixel")
            };
            all.filter(is_other).collect()
        }
    }

    /// The word is seen in the text as it is once it is written there: nothing is over anything,
    /// and what comes after it is behind it, on the next line if need be. Below it there is a line,
    /// and nowhere else.
    // Mutation checks: paint the text as it is, too; leave out the line below it, or have it below
    // all of the text; break no line for the word; make no more room for it, in a
    // text view or a label.
    #[test]
    fn a_word_stands_in_the_text_while_it_is_composed() {
        let all: [(&str, Field, &'static str, &'static str); 9] = [
            ("entry", ENTRY, "ab cd", "ab mmcd"),
            ("search", SEARCH, "ab cd", "ab mmcd"),
            ("password", PASSWORD, "ab cd", "ab mmcd"),
            (
                "hidden",
                |text| {
                    use crate::widgets::entry::EntryExt as _;
                    ENTRY(text).visibility(false)
                },
                "ab cd",
                "ab mmcd",
            ),
            ("label", LABEL, "ab cd", "ab mmcd"),
            (
                "label with something beside it",
                |text| {
                    let beside = w::box_(Orientation::Vertical, []).class("below");
                    let all = [LABEL(text), beside.width_request(10)];
                    w::box_(Orientation::Horizontal, all)
                },
                "ab cd",
                "ab mmcd",
            ),
            ("view", VIEW, "one\nab cd\nlast", "one\nab mmcd\nlast"),
            (
                "wrapped",
                WRAPPED,
                "one\nmmmmmm m cd\nlast",
                "one\nmmmmmm m mmcd\nlast",
            ),
            ("first", ENTRY, "cd", "mmcd"),
        ];
        for scale in [1.0, 1.25, 1.75] {
            for (kind, field, text, written) in all {
                let is_label = kind.starts_with("label");
                let begins: &[Do] = match kind {
                    _ if is_label => &[TAB, Do::Key(keysyms::KEY_Return), END, LEFT, LEFT],
                    "view" | "wrapped" => &[TAB, END, LEFT, LEFT, LEFT, LEFT, LEFT, LEFT, LEFT],
                    _ => &[TAB, END, LEFT, LEFT],
                };
                let steps = [begins, &[Do::Compose("mm"), Do::Compose("")]].concat();
                let (told, composed) = play(field, text, scale, &steps);
                assert_eq!(told, [""; 0], "{kind}: the text is another");
                // A label shows that it has the focus, and has no caret with it.
                let begins_as: &[Do] = if is_label { &[TAB] } else { &[] };
                let (_, expected) = play(field, written, scale, begins_as);
                let at = begins.len() + 1;
                let differs = composed.differs(at, &expected, begins_as.len());
                let lines = differs.iter().map(|it| it.1);
                let (top, bottom) = (lines.clone().min(), lines.max());
                let (Some(top), Some(bottom)) = (top, bottom) else {
                    panic!("{kind} at {scale}: no line below the word");
                };
                let thick = f64::from(bottom - top + 1);
                assert!(
                    thick <= 2.0 * scale + 1.0,
                    "{kind} at {scale}: {top} to {bottom}"
                );
                // Of all its letters, and of no others.
                let mut across: Vec<u32> = differs.iter().map(|it| it.0).collect();
                across.sort_unstable();
                across.dedup();
                let wide = across.len() as f64 / scale;
                let letter = if matches!(kind, "password" | "hidden") {
                    7.0
                } else {
                    15.0
                };
                assert!(
                    wide > 2.0 * letter && wide < 45.0,
                    "{kind} at {scale}: {wide}"
                );
                let (left, right) = (across[0], across[across.len() - 1]);
                assert_eq!(
                    (right - left + 1) as usize,
                    across.len(),
                    "{kind} at {scale}"
                );
                // It is gone with the word.
                assert_eq!(
                    composed.differs(at + 1, &composed, at - 1),
                    [],
                    "{kind} at {scale}"
                );
            }
        }
    }

    /// What is selected gives way to the word, as GTK has it, and is there again if that comes to
    /// nothing.
    // Mutation check: leave it in the text that is shown.
    #[test]
    fn a_word_is_composed_in_the_place_of_what_is_selected() {
        let back = Do::Shift(keysyms::KEY_Left);
        for (kind, field) in [ENTRY, SEARCH, PASSWORD, VIEW].into_iter().enumerate() {
            let steps = [
                TAB,
                END,
                LEFT,
                back,
                back,
                Do::Compose("mm"),
                Do::Compose(""),
            ];
            let (told, composed) = play(field, "abcde", 1.0, &steps);
            assert_eq!(told, [""; 0], "{kind}: the text is another");
            let (_, expected) = play(field, "abmme", 1.0, &[]);
            let differs = composed.differs(6, &expected, 0);
            let lines: std::collections::BTreeSet<u32> = differs.iter().map(|it| it.1).collect();
            assert!((1..=2).contains(&lines.len()), "{kind}: {lines:?}");
            assert_eq!(composed.differs(7, &composed, 5), [], "{kind}");
            assert_ne!(composed.differs(5, &composed, 3), [], "{kind}: control");
        }
    }

    /// A click while a word is composed is on what is seen there: the letters behind it are further
    /// on than they are in the text. In the word it is where that goes.
    // Mutation checks, of a field and of a text view: go by the text without the word; go by the one
    // with it. And leave out how far it is moved.
    #[test]
    fn a_click_is_on_what_is_seen_beside_the_word() {
        const X: Do = Do::Key(keysyms::KEY_x);
        for (kind, field) in [ENTRY, SEARCH, PASSWORD, VIEW].into_iter().enumerate() {
            // Six letters of which all are as wide.
            let (_, all) = play(field, "mmmmmm", 1.0, &[]);
            let (_, none) = play(field, "", 1.0, &[]);
            let ink = all.differs(0, &none, 0).into_iter();
            // Not what clears a search.
            let ink: Vec<(u32, u32)> = ink.filter(|it| it.0 < 150).collect();
            let middle = f64::from(ink[ink.len() / 2].1);
            let ink: Vec<u32> = ink.iter().map(|it| it.0).collect();
            let (left, right) = (ink.iter().min(), ink.iter().max());
            let (left, right) = (left.expect("letters"), right.expect("letters"));
            let (left, letter) = (f64::from(*left), f64::from(right - left + 1) / 6.0);
            for (seen, expected) in [(0, 0), (1, 1), (2, 2), (3, 2), (4, 2), (5, 3), (6, 4)] {
                let at = left + letter * (f64::from(seen) + 0.2);
                let steps = [
                    TAB,
                    END,
                    LEFT,
                    LEFT,
                    Do::Compose("mm"),
                    Do::Click(at, middle),
                    X,
                ];
                let (told, _) = play(field, "mmmm", 1.0, &steps);
                let typed = told.first().and_then(|text| text.find('x'));
                assert_eq!(typed, Some(expected), "{kind} at {seen}: {told:?}");
            }
        }

        // In a field that is full the line is moved. Nothing else is as wide as what is below the
        // word.
        let long = "mmmmmmmmmmmmmmmmmmmmmmmmmmmmmm";
        for (kind, field) in [ENTRY, VIEW].into_iter().enumerate() {
            let before = [TAB, END, LEFT, LEFT, LEFT, Do::Compose("mm")];
            let (_, seen) = play(field, long, 1.0, &before);
            let is_ink = |x: u32, y| seen.frames.pixel(6, x, y).is_some_and(|it| it.0 < 100);
            let begins = (0..SIZE.1).find_map(|y| {
                let mut starts = 0..SIZE.0 - 26;
                let start = starts.find(|&x| (x..x + 26).all(|x| is_ink(x, y)));
                start.map(|x| (f64::from(x), f64::from(y)))
            });
            let (begins, below) = begins.expect("the line below the word");
            let click = Do::Click(begins - 2.3 * 17.0, below - 8.0);
            let steps = [&before[..], &[click, X]].concat();
            let (told, _) = play(field, long, 1.0, &steps);
            let typed = told[0].find('x').expect("typed");
            assert!((24..=26).contains(&typed), "{kind}: {typed}");
        }
    }

    /// A word from right to left is seen where its letters are, and has the caret at its left once
    /// it is written: also in a field that is full, and if it is too wide for that.
    // Mutation checks: go by the order of the letters for where it is, or for where the caret is.
    #[test]
    fn a_word_from_right_to_left_is_seen_with_its_caret() {
        const LONG: &str = "\u{5d0}\u{5d0}\u{5d0}\u{5d0}\u{5d0}\u{5d0}\u{5d0}\u{5d0}\u{5d0}\u{5d0}\
            \u{5d0}\u{5d0}\u{5d0}\u{5d0}\u{5d0}\u{5d0}\u{5d0}\u{5d0}\u{5d0}\u{5d0}\
            \u{5d0}\u{5d0}\u{5d0}\u{5d0}\u{5d0}\u{5d0}\u{5d0}\u{5d0}\u{5d0}\u{5d0}";
        const WORD: &str = "\u{5d0}\u{5d0}";
        // The caret at the end of a field is beside what there is room for.
        fn beside(field: View<String>) -> View<String> {
            let beside = w::box_(Orientation::Vertical, [])
                .width_request(10)
                .class("bare");
            w::box_(Orientation::Horizontal, [field.hexpand(true), beside])
        }
        let fields: [Field; 2] = [|text| beside(ENTRY(text)), |text| beside(VIEW(text))];
        for (kind, field) in fields.into_iter().enumerate() {
            // Where the caret is, which is all that is another with one than without.
            let caret = |seen: &Picture, at: usize| {
                let across = seen.differs(at, seen, at - 1).into_iter().map(|it| it.0);
                (across.clone().min(), across.max())
            };
            let all = [TAB, END, Do::Compose(WORD), Do::ComposeAt(WORD, 4)];
            let (_, seen) = play(field, LONG, 1.0, &all);
            let is_ink = |x: u32, y| seen.frames.pixel(3, x, y).is_some_and(|it| it.0 < 100);
            let begins = (0..SIZE.1).find_map(|y| {
                let mut starts = 0..SIZE.0 - 18;
                starts.find(|&x| (x..x + 18).all(|x| is_ink(x, y)))
            });
            assert!(begins.is_some_and(|x| x < 3), "{kind}: {begins:?}");
            let (left, right) = caret(&seen, 4);
            assert!(
                left.is_some() && right < Some(3),
                "{kind}: {left:?} {right:?}"
            );

            let long = LONG.len() as i32;
            for (at, place) in [(long, 0..3), (0, 187..192)] {
                let all = [TAB, Do::ComposeAt(LONG, at)];
                let (_, seen) = play(field, "", 1.0, &all);
                let is_column = |x: &u32| {
                    let ink = (0..SIZE.1)
                        .filter(|y| seen.frames.pixel(2, *x, *y).is_some_and(|it| it.0 < 100));
                    ink.count() > 18
                };
                let column = (0..SIZE.0).find(is_column);
                let is_there = column.is_some_and(|x| place.contains(&x));
                assert!(is_there, "{kind} with the caret at {at}: {column:?}");
            }
        }
    }
}
