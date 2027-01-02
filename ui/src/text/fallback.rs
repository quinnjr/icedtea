//! Another font for what the font of a text has no glyph for, such as Chinese in a Latin one.
//!
//! Only a text that comes out of the shaper with a missing glyph gets here, so any other costs
//! nothing. It is cut where the font changes, and each part shaped with its own.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
#[cfg(feature = "fontconfig")]
use std::time::{Duration, Instant};

use skia_rs_safe::text::{Font, ShapedRun, Typeface};
use unicode_segmentation::UnicodeSegmentation as _;
use zeroize::Zeroize as _;

use super::{BoundedCache, FontDatabase, FontFace};

/// A font by its place: the file, and which one in there.
type Place = (PathBuf, u32);

/// How many fonts are kept to stand in for one, and for how many.
const FOUND_MOST: usize = 16;

/// What all of the process have learned: each start menu that opens has a new [`FontDatabase`].
static ANSWERS: LazyLock<Arc<Mutex<Answers>>> = LazyLock::new(Arc::default);

struct Answers {
    /// The fonts that stood in for each, the last to be found at the end.
    found: Vec<(Place, Vec<FontFace>)>,
    lacking: Lacking,
    #[cfg(feature = "fontconfig")]
    budget: Budget,
}

impl Default for Answers {
    fn default() -> Self {
        Self {
            found: Vec::new(),
            lacking: Lacking::new(1024),
            #[cfg(feature = "fontconfig")]
            budget: Budget::new(Instant::now()),
        }
    }
}

/// How often fontconfig may be asked. That takes it a part of a millisecond, and is needed once for
/// each script. A text with more characters that nobody has than are kept would have it asked
/// without end.
#[cfg(feature = "fontconfig")]
struct Budget {
    left: u32,
    /// Until when what is `left` has been counted.
    at: Instant,
}

#[cfg(feature = "fontconfig")]
impl Budget {
    const MOST: u32 = 1024;
    /// There is one more after this.
    const EACH: Duration = Duration::from_millis(20);

    fn new(now: Instant) -> Self {
        Self {
            left: Self::MOST,
            at: now,
        }
    }

    fn take(&mut self, now: Instant) -> bool {
        let more = now.saturating_duration_since(self.at).as_nanos() / Self::EACH.as_nanos();
        let more = u32::try_from(more).unwrap_or(u32::MAX);
        if more >= Self::MOST - self.left {
            *self = Self::new(now);
        } else {
            self.left += more;
            self.at += Self::EACH * more;
        }
        let may = self.left > 0;
        self.left = self.left.saturating_sub(1);
        may
    }
}

/// Characters of a text that may be a password: they are wiped with this.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Characters(String);

impl Drop for Characters {
    fn drop(&mut self) {
        self.0.zeroize();
        #[cfg(test)]
        tests::WIPED.set(tests::WIPED.get() + 1);
    }
}

/// What no font has, of those that are installed, by the font that it was to be drawn with.
pub(crate) struct Lacking(BoundedCache<(Place, Characters), ()>);

impl Default for Lacking {
    fn default() -> Self {
        Self::new(256)
    }
}

impl Lacking {
    fn new(capacity: usize) -> Self {
        Self(BoundedCache::new(capacity))
    }

    /// Leave nothing in memory that is not in `text`.
    pub(crate) fn keep_those_in(&mut self, text: &str) {
        self.0
            .forget(|(_, characters)| !text.contains(&characters.0));
    }
}

/// What a [`FontDatabase`] knows of other fonts.
pub(super) struct Fallbacks {
    answers: Arc<Mutex<Answers>>,
    /// In place of what everybody knows, while a text is laid out that is secret.
    apart: Option<Lacking>,
    was_put_off: bool,
    /// How often that was.
    put_off: usize,
}

impl Default for Fallbacks {
    fn default() -> Self {
        Self {
            answers: Arc::clone(&ANSWERS),
            apart: None,
            was_put_off: false,
            put_off: 0,
        }
    }
}

impl Fallbacks {
    fn answers(&self) -> MutexGuard<'_, Answers> {
        self.answers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Have what is lacking be noted in `apart`, if that is any. Returns where it was before.
    pub(super) fn go_apart(&mut self, apart: Option<Lacking>) -> Option<Lacking> {
        std::mem::replace(&mut self.apart, apart)
    }

    pub(super) fn are_apart(&self) -> bool {
        self.apart.is_some()
    }

    /// Whether a font was not looked for since the last call, as there was too much of that.
    pub(super) fn was_put_off(&mut self) -> bool {
        let was_put_off = std::mem::take(&mut self.was_put_off);
        self.put_off += usize::from(was_put_off);
        was_put_off
    }

    /// How many texts had to do without a font that was not looked for.
    pub(super) fn put_off(&self) -> usize {
        self.put_off
    }

    /// Leave nothing of a text.
    pub(super) fn forget(&mut self) {
        self.answers().lacking.0.clear();
    }

    fn is_lacking(&self, asked: &(Place, Characters)) -> bool {
        match &self.apart {
            Some(lacking) => lacking.0.get(asked).is_some(),
            None => self.answers().lacking.0.get(asked).is_some(),
        }
    }

    fn note_lacking(&mut self, asked: (Place, Characters)) {
        match &mut self.apart {
            Some(lacking) => lacking.0.insert(asked, ()),
            None => self.answers().lacking.0.insert(asked, ()),
        }
    }

    /// Those that stood in for the font at `of`.
    fn found(&self, of: &Place) -> Vec<FontFace> {
        let answers = self.answers();
        let found = answers.found.iter().find(|it| it.0 == *of);
        found.map(|it| it.1.clone()).unwrap_or_default()
    }

    fn note_found(&self, of: Place, face: FontFace) {
        let found = &mut self.answers().found;
        let at = found.iter().position(|it| it.0 == of);
        let at = at.unwrap_or_else(|| {
            if found.len() == FOUND_MOST {
                found.remove(0);
            }
            found.push((of, Vec::new()));
            found.len() - 1
        });
        let known = &mut found[at].1;
        if known.contains(&face) {
            return;
        }
        if known.len() == FOUND_MOST {
            known.remove(0);
        }
        known.push(face);
    }
}

/// How many characters of a cluster have to be in its font. More are drawn if they are.
const CLUSTER_MOST: usize = 8;

fn place(face: &FontFace) -> Place {
    (face.path.clone(), face.in_file())
}

/// Whether a font without a glyph for `character` draws nothing for it, and no box.
fn is_never_seen(character: char) -> bool {
    character.is_control()
        || matches!(character,
            '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}'..='\u{1160}' | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}'
            | '\u{ffa0}' | '\u{fff0}'..='\u{fff8}' | '\u{e0000}'..='\u{e0fff}')
}

fn has_all(typeface: &Typeface, characters: &str) -> bool {
    let mut characters = characters.chars();
    characters.all(|it| typeface.lookup_glyph(it).is_some_and(|glyph| glyph != 0))
}

/// Whether the glyphs are outlines. The renderer draws nothing for the pictures that some emoji
/// fonts have instead, and a box says at least that there is something.
#[cfg(feature = "fontconfig")]
fn has_outlines(typeface: &Typeface) -> bool {
    let tables = [b"glyf", b"CFF ", b"CFF2"];
    tables.iter().any(|it| typeface.table(it).is_some())
}

impl FontDatabase {
    /// `runs` are `text` as it is shaped with `font`, which is that of `face`, and has not all of
    /// it: have the rest shaped with other fonts, if there are any that have it. Returns how far
    /// those go above the line and below it.
    pub(super) fn fall_back(
        &mut self,
        runs: &mut Vec<ShapedRun>,
        text: &str,
        face: &FontFace,
        font: &Font,
    ) -> (f32, f32) {
        let mut reach = (0.0f32, 0.0f32);
        let Some(typeface) = self.typeface(face) else {
            return reach;
        };
        let mut parts = self.parts(text, face, &typeface);
        if parts.iter().all(|(_, other)| other.is_none()) {
            return reach;
        }
        // The shaper has gone by the direction of the whole.
        let glyphs = || runs.iter().flat_map(|run| &run.glyphs);
        let ends = glyphs().next().zip(glyphs().last());
        if ends.is_some_and(|(first, last)| first.cluster > last.cluster) {
            parts.reverse();
        }
        let mut shaped = Vec::new();
        for (range, other) in parts {
            let other = other.and_then(|other| self.font(&other, font.size()));
            let font = other.as_ref().unwrap_or(font);
            let Some(part) = self.shaper.shape_auto(&text[range.clone()], font) else {
                return (0.0, 0.0);
            };
            if other.is_some() {
                for glyph in part.iter().flat_map(|run| &run.glyphs) {
                    let ink = font.glyph_bounds(glyph.glyph_id.0);
                    reach.0 = reach.0.max(-(ink.top + glyph.y_offset));
                    reach.1 = reach.1.max(ink.bottom + glyph.y_offset);
                }
            }
            shaped.extend(part.into_iter().map(|run| ShapedRun {
                start: range.start + run.start,
                end: range.start + run.end,
                ..run
            }));
        }
        *runs = shaped;
        reach
    }

    /// `text` where its font changes, and which that is, unless it is `face`.
    fn parts(
        &mut self,
        text: &str,
        face: &FontFace,
        typeface: &Typeface,
    ) -> Vec<(Range<usize>, Option<FontFace>)> {
        let mut parts: Vec<(Range<usize>, Option<FontFace>)> = Vec::new();
        // The font of the last part, if that is another.
        let mut other: Option<std::sync::Arc<Typeface>> = None;
        for (start, cluster) in text.grapheme_indices(true) {
            let end = start + cluster.len();
            let seen = cluster.chars().filter(|it| !is_never_seen(*it));
            // With all the room that it may need: what is left behind as it grows is not wiped.
            let mut all = String::with_capacity(4 * CLUSTER_MOST);
            all.extend(seen.take(CLUSTER_MOST));
            let mut seen = all;
            let is_in_other = other.as_ref().is_some_and(|other| has_all(other, &seen));
            // A space does not end a part: words from right to left would be the wrong way round.
            let stays = is_in_other && seen.chars().all(char::is_whitespace);
            let is_own = !stays && has_all(typeface, &seen);
            let is_next = is_own || !is_in_other;
            let next = if is_next && !is_own {
                self.stand_in(face, typeface, &seen)
            } else {
                None
            };
            seen.zeroize();
            match parts.last_mut() {
                Some((range, last)) if !is_next || *last == next => range.end = end,
                _ => {
                    other = next.as_ref().and_then(|next| self.typeface(next));
                    parts.push((start..end, next));
                }
            }
        }
        parts
    }

    /// A font that has `characters`, which `face` has not all of: one that stood in for it
    /// before, or else what fontconfig says.
    fn stand_in(
        &mut self,
        face: &FontFace,
        typeface: &Typeface,
        characters: &str,
    ) -> Option<FontFace> {
        let of = place(face);
        for known in self.fallbacks.found(&of) {
            let typeface = self.typeface(&known);
            if typeface.is_some_and(|it| has_all(&it, characters)) {
                return Some(known);
            }
        }
        let asked = (of, Characters(characters.to_owned()));
        if self.fallbacks.is_lacking(&asked) {
            return None;
        }
        let answer = self.ask(face, typeface, characters);
        if let Some(answer) = &answer {
            self.fallbacks.note_found(asked.0, answer.clone());
        } else if !self.fallbacks.was_put_off {
            self.fallbacks.note_lacking(asked);
        }
        answer
    }

    /// The font with `characters` that goes best with `face`, as fontconfig says.
    #[cfg(feature = "fontconfig")]
    fn ask(&mut self, face: &FontFace, typeface: &Typeface, characters: &str) -> Option<FontFace> {
        use super::{FontQuery, FontStyle};
        use crate::css::value::FontFamily;
        use skia_rs_safe::text::FontSlant;

        let fontconfig = self.fontconfig.as_ref()?;
        if !self.fallbacks.answers().budget.take(Instant::now()) {
            self.fallbacks.was_put_off = true;
            return None;
        }
        let style = typeface.style();
        let query = FontQuery {
            families: &[FontFamily::Named(face.family.as_str().into())],
            weight: f32::from(style.weight.0),
            style: match style.slant {
                FontSlant::Upright => FontStyle::Normal,
                FontSlant::Italic => FontStyle::Italic,
                FontSlant::Oblique => FontStyle::Oblique(14.0),
            },
            stretch: 100.0,
        };
        let faces = ranked(fontconfig, &query, characters)?;
        for face in faces {
            let Some(typeface) = self.typeface(&face) else {
                continue;
            };
            if !has_all(&typeface, characters) {
                // Those that have it are the first.
                return None;
            }
            if has_outlines(&typeface) {
                return Some(face);
            }
        }
        None
    }

    #[cfg(not(feature = "fontconfig"))]
    fn ask(&mut self, _: &FontFace, _: &Typeface, _: &str) -> Option<FontFace> {
        None
    }
}

/// The fonts that go best with `query` and have `characters`, the best one first.
#[cfg(feature = "fontconfig")]
fn ranked(
    fontconfig: &fontconfig::Fontconfig,
    query: &super::FontQuery<'_>,
    characters: &str,
) -> Option<Vec<FontFace>> {
    use fontconfig::{CharSet, UnicodeCoverage};

    /// How many are looked at. The first may have pictures only.
    const RANKED_MOST: usize = 8;

    let mut pattern = super::fc_pattern(fontconfig, query)?;
    let mut set = CharSet::new(fontconfig).ok()?;
    for character in characters.chars() {
        set.add_char(character).ok()?;
    }
    pattern.add_charset(set).ok()?;
    // Not `font_match`, which would keep 2 KiB for ever (see `MATCHED`). This frees all that
    // it was asked with, the characters as well, but fontconfig does not wipe them.
    //
    // 0.11.0 has the two values the wrong way round. If that is mended, the list has only
    // those that have something which the ones before have not, which would do as well.
    let ranked = pattern.sort_fonts(UnicodeCoverage::Trim).ok()?;
    let mut faces: Vec<FontFace> = Vec::new();
    for ranked in ranked.iter().filter_map(|it| super::fc_face(&it)) {
        if !faces.iter().any(|it| place(it) == place(&ranked)) {
            faces.push(ranked);
        }
        if faces.len() == RANKED_MOST {
            break;
        }
    }
    Some(faces)
}

/// A font file as it is on the disk, of which only what is looked at takes memory, and that once
/// for all programs. One with Chinese is some 20 MB.
pub(super) struct Mapped {
    start: *mut std::ffi::c_void,
    length: usize,
}

// SAFETY: it is only read.
unsafe impl Send for Mapped {}
// SAFETY: it is only read.
unsafe impl Sync for Mapped {}

impl Mapped {
    /// The file at `path`, unless it is a small one, which is as well read.
    pub(super) fn large(path: &Path) -> Option<Self> {
        use rustix::mm::{MapFlags, ProtFlags, mmap};
        let file = std::fs::File::open(path).ok()?;
        let length = usize::try_from(file.metadata().ok()?.len()).ok()?;
        if length < 2 << 20 {
            return None;
        }
        // SAFETY: a new mapping, wherever there is room. Who writes to the file changes what is
        // read here, and who cuts it off ends this process with a `SIGBUS`. We take that risk, as
        // every program with FreeType does: package managers put a new file in the place of a
        // font, and this one stays as it is. The session stays locked if that ends the locker.
        let start = unsafe {
            mmap(
                std::ptr::null_mut(),
                length,
                ProtFlags::READ,
                MapFlags::PRIVATE,
                &file,
                0,
            )
        };
        let start = start.ok()?;
        Some(Self { start, length })
    }
}

impl AsRef<[u8]> for Mapped {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: `length` bytes are mapped there for as long as this is.
        unsafe { std::slice::from_raw_parts(self.start.cast(), self.length) }
    }
}

impl Drop for Mapped {
    fn drop(&mut self) {
        // SAFETY: nobody has what is in there without this.
        let _ = unsafe { rustix::mm::munmap(self.start, self.length) };
    }
}

/// Whether `text` is higher than a line of letters, for a test that needs that. It depends on what
/// fonts there are.
#[cfg(test)]
pub(crate) fn is_higher_than_a_line(text: &str) -> bool {
    let layout = super::TextLayout::build(
        text,
        &super::TextStyle::from_computed(&crate::css::computed::ComputedStyle::default()),
        &mut FontDatabase::new(),
        None,
        super::WrapMode::None,
        super::Ellipsize::None,
    );
    let is_higher = layout.lines[0].runs[0].shaped.higher.0 > 2.0;
    if !is_higher {
        eprintln!("SKIPPED: {text:?} is not higher than a line, or no font has it");
    }
    is_higher
}

/// These need fonts with Chinese, such as those of `fonts-noto-cjk`, and with Hebrew.
#[cfg(all(test, feature = "fontconfig"))]
mod tests {
    use std::cell::Cell;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use super::{Answers, Budget, Lacking, place};
    use crate::css::value::{FontFamily, FontStyle, GenericFamily, Keyword};
    use crate::text::{
        Ellipsize, FontDatabase, FontFace, FontQuery, ShapeKey, ShapedText, TextLayout, TextStyle,
        WrapMode, load_typeface,
    };

    thread_local! {
        /// How often a [`super::Characters`] was wiped.
        pub(super) static WIPED: Cell<usize> = const { Cell::new(0) };
    }

    const LEFT: u32 = Budget::MOST - 1;

    /// Nothing is known to it yet, whatever other tests have asked, and it can not ask more
    /// often with time.
    fn fonts() -> FontDatabase {
        let mut fonts = FontDatabase::new();
        fonts.fallbacks.answers = Arc::new(Mutex::new(Answers::default()));
        let later = Instant::now() + Duration::from_secs(3600);
        // One that is full begins to count anew.
        fonts.fallbacks.answers().budget = Budget {
            left: LEFT,
            at: later,
        };
        fonts
    }

    fn asked(fonts: &FontDatabase) -> u32 {
        LEFT - fonts.fallbacks.answers().budget.left
    }

    /// Whether there is a font with `characters`, for a test that needs one.
    fn is_there(fonts: &FontDatabase, characters: &str) -> bool {
        let is_there = fonts.fontconfig.as_ref().is_some_and(|fontconfig| {
            let mut pattern = fontconfig::Pattern::new(fontconfig).expect("a pattern");
            let mut set = fontconfig::CharSet::new(fontconfig).expect("a set");
            for character in characters.chars() {
                set.add_char(character).expect("room");
            }
            pattern.add_charset(set).expect("room");
            let listed = fontconfig::list_fonts(&pattern, None).expect("a list");
            listed.iter().next().is_some()
        });
        if !is_there {
            eprintln!("SKIPPED: no font with {characters:?} is installed");
        }
        is_there
    }

    /// The font that stands in for `face`, for a Chinese text.
    fn chinese(fonts: &mut FontDatabase) -> Option<FontFace> {
        if !is_there(fonts, "你") {
            return None;
        }
        let face = face(fonts);
        shape(fonts, "你", &face);
        Some(fonts.fallbacks.found(&place(&face))[0].clone())
    }

    /// Whether a font with `characters` has more than pictures of them.
    fn is_outlined(fonts: &mut FontDatabase, characters: &str) -> bool {
        let sans = face(fonts);
        let typeface = fonts.typeface(&sans).expect("a typeface");
        super::has_all(&typeface, characters) || fonts.ask(&sans, &typeface, characters).is_some()
    }

    fn nobodys(at: u32) -> char {
        char::from_u32(0x10_0000 + at).expect("for private use")
    }

    fn face(fonts: &mut FontDatabase) -> FontFace {
        let face = fonts.match_face(&FontQuery {
            families: &[FontFamily::Generic(GenericFamily::SansSerif)],
            weight: 400.0,
            style: FontStyle::Normal,
            stretch: 100.0,
        });
        face.expect("a font")
    }

    fn shape(fonts: &mut FontDatabase, text: &str, face: &FontFace) -> std::rc::Rc<ShapedText> {
        fonts.shape(&ShapeKey {
            text,
            face,
            size_px: 20.0,
            letter_spacing_px: 0.0,
            features: &[],
            variations: &[],
            transform: Keyword::None,
        })
    }

    /// The glyphs of a text, by the family of their font, from left to right.
    fn glyphs(text: &ShapedText) -> Vec<(String, u16)> {
        let runs = text.blobs.iter().flat_map(|blob| blob.runs());
        runs.flat_map(|run| {
            let family = run.font.typeface().expect("a typeface").family_name();
            run.glyphs.iter().map(move |it| (family.to_owned(), *it))
        })
        .collect()
    }

    // Mutation check: shape it all with the font of the text.
    #[test]
    fn what_the_font_has_not_is_drawn_with_one_that_has_it() {
        let mut fonts = fonts();
        if !is_there(&fonts, "你好") {
            return;
        }
        let face = face(&mut fonts);
        let own = fonts.typeface(&face).expect("a typeface");
        let own = own.family_name();
        assert_eq!(fonts.typeface(&face).unwrap().lookup_glyph('你'), None);

        let text = shape(&mut fonts, "Li 你好, Mo", &face);
        let drawn = glyphs(&text);
        assert_eq!(drawn.len(), 9);
        assert!(drawn.iter().all(|(_, glyph)| *glyph != 0), "{drawn:?}");
        let is_own: Vec<bool> = drawn.iter().map(|(family, _)| family == own).collect();
        let expected = [true, true, true, false, false, true, true, true, true];
        assert_eq!(is_own, expected, "{drawn:?}");

        // As wide as its parts. A Chinese character is as wide as it is high.
        let mut width = |text| shape(&mut fonts, text, &face).metrics.width;
        assert_eq!(width("你好"), 40.0);
        let parts = width("Li ") + 40.0 + width(", Mo");
        assert!((text.metrics.width - parts).abs() < 0.01);
        assert_eq!(
            text.metrics.line_height,
            shape(&mut fonts, "Li", &face).metrics.line_height
        );
    }

    // Mutation check: do not add where a part begins to its clusters.
    #[test]
    fn the_caret_goes_from_character_to_character_in_another_font() {
        let mut fonts = fonts();
        if !is_there(&fonts, "你好") {
            return;
        }
        let style = TextStyle {
            size_px: 20.0,
            ..TextStyle::from_computed(&crate::css::computed::ComputedStyle::default())
        };
        let text = "a你好b";
        let layout = TextLayout::build(
            text,
            &style,
            &mut fonts,
            None,
            WrapMode::None,
            Ellipsize::None,
        );
        let at = |byte| layout.caret_rect(byte).x;
        assert_eq!(at(4) - at(1), 20.0);
        assert_eq!(at(7) - at(4), 20.0);
        assert!(at(8) > at(7));
        assert_eq!(layout.selection_rects(1..7)[0].width, 40.0);
        assert_eq!(layout.byte_at((at(4) + 1.0, 1.0)), 4);
    }

    // Mutation checks: look for a line break as well; do not keep which have stood in.
    #[test]
    fn a_font_is_only_looked_for_once_and_not_for_a_plain_text() {
        let mut fonts = fonts();
        let face = face(&mut fonts);
        shape(&mut fonts, "Naïve café – 5 €\n", &face);
        assert_eq!(asked(&fonts), 0);
        assert!(fonts.fallbacks.found(&place(&face)).is_empty());
        if !is_there(&fonts, "你好世界") {
            return;
        }
        for text in ["你", "你好", "世界", "a 界"] {
            shape(&mut fonts, text, &face);
        }
        assert_eq!(asked(&fonts), 1);
    }

    /// Each start menu that opens has a new one.
    // Mutation checks: do not keep what is lacking; keep it in each database.
    #[test]
    fn what_no_font_has_is_asked_for_once_by_all_databases() {
        let one = FontDatabase::new().fallbacks.answers;
        assert!(Arc::ptr_eq(&one, &FontDatabase::new().fallbacks.answers));

        let mut fonts = fonts();
        let face = face(&mut fonts);
        for opened in 0..3 {
            let mut other = FontDatabase::new();
            other.fallbacks.answers = Arc::clone(&fonts.fallbacks.answers);
            for text in ["a", "b", "c"] {
                let text = shape(&mut other, &format!("{text}{}", nobodys(0)), &face);
                assert_eq!(glyphs(&text).last().expect("a box").1, 0);
            }
            assert_eq!(asked(&fonts), 1, "{opened}");
        }
        for at in 0..2000 {
            fonts
                .fallbacks
                .note_lacking((place(&face), super::Characters(format!("{at}"))));
        }
        assert_eq!(fonts.fallbacks.answers().lacking.0.len(), 1024);
    }

    // Mutation checks: never have more again; have more than the most; forget the part of a wait
    // that was not enough; ask without end.
    #[test]
    fn a_font_can_be_looked_for_again_after_a_while() {
        let start = Instant::now();
        let mut budget = Budget::new(start);
        let mut taken = |after: Duration| {
            let times = std::iter::from_fn(|| budget.take(start + after).then_some(()));
            times.take(5000).count()
        };
        let most = Budget::MOST as usize;
        assert_eq!(taken(Duration::ZERO), most);
        assert_eq!(taken(Budget::EACH / 2), 0);
        assert_eq!(taken(Budget::EACH * 3 / 2), 1);
        assert_eq!(taken(Budget::EACH * 2), 1);
        assert_eq!(taken(Budget::EACH * 12), 10);
        assert_eq!(taken(Duration::from_secs(3600)), most);
        assert_eq!(taken(Duration::from_secs(1)), 0, "the clock went back");
    }

    // Mutation checks: keep the box as it is shaped; note it as lacking.
    #[test]
    fn a_text_that_had_to_wait_for_its_font_gets_it() {
        let mut fonts = fonts();
        if !is_there(&fonts, "你") {
            return;
        }
        let face = face(&mut fonts);
        fonts.fallbacks.answers().budget.left = 0;
        assert_eq!(glyphs(&shape(&mut fonts, "你", &face))[0].1, 0);
        fonts.fallbacks.answers().budget.left = 1;
        assert_ne!(glyphs(&shape(&mut fonts, "你", &face))[0].1, 0);
    }

    /// Whoever keeps the layout has it made anew, for each width, and only then.
    // Mutation checks, in `Layouts` and `Caption`: keep one that is waiting; keep it for when the
    // width is that one again.
    #[test]
    fn a_layout_that_had_to_wait_for_a_font_is_not_kept() {
        use crate::css::computed::ResolveEnv;
        use crate::widgets::layouts::{Caption, Layouts};
        let mut fonts = fonts();
        if !is_there(&fonts, "你") {
            return;
        }
        let is_drawn = |layout: &TextLayout| {
            let runs = &layout.lines[0].runs;
            let glyphs: Vec<_> = runs.iter().flat_map(|run| glyphs(&run.shaped)).collect();
            glyphs.iter().all(|(_, glyph)| *glyph != 0)
        };
        let mut layouts = Layouts::new(&ResolveEnv::default());
        let mut caption = Caption::new("你", &ResolveEnv::default());
        let (wrap, ellipsize) = (WrapMode::None, Ellipsize::None);
        let mut current = TextLayout::build("", layouts.style(), &mut fonts, None, wrap, ellipsize);
        let mut fit = |fonts: &mut FontDatabase, width| {
            let mut built = 0;
            layouts.fit(&mut current, "你", width, |style| {
                built += 1;
                TextLayout::build("你", style, fonts, width, wrap, ellipsize)
            });
            (built, is_drawn(&current))
        };
        fonts.fallbacks.answers().budget.left = 0;
        assert_eq!(fit(&mut fonts, None), (1, false));
        assert_eq!(fit(&mut fonts, Some(90.0)), (1, false));
        assert!(!is_drawn(caption.layout(&mut fonts)));
        fonts.fallbacks.answers().budget.left = 1;
        assert_eq!(fit(&mut fonts, None), (1, true));
        assert_eq!(fit(&mut fonts, None), (0, true));
        assert_eq!(fit(&mut fonts, Some(90.0)), (1, true));
        assert_eq!(fit(&mut fonts, None), (0, true));
        assert!(is_drawn(caption.layout(&mut fonts)));
    }

    // Mutation checks: let a password leave what is lacking for it with the others; forget it
    // from one layout to the next; do not wipe what was asked; keep what is not in the text.
    #[test]
    fn what_no_font_has_of_a_password_is_only_known_to_its_field() {
        let mut fonts = fonts();
        let face = face(&mut fonts);
        shape(&mut fonts, &nobodys(0).to_string(), &face);
        let mut lacking = Lacking::default();
        let text = format!("a{}", nobodys(1));
        for _ in 0..3 {
            fonts.apart(&mut lacking, |fonts| shape(fonts, &text, &face));
            assert_eq!(asked(&fonts), 2);
        }
        assert_eq!(lacking.0.len(), 1);
        assert_eq!(fonts.fallbacks.answers().lacking.0.len(), 1);
        assert!(!fonts.fallbacks.are_apart());

        lacking.keep_those_in(&text);
        assert_eq!(lacking.0.len(), 1);
        let before = WIPED.get();
        lacking.keep_those_in("a");
        assert_eq!(lacking.0.len(), 0);
        assert_eq!(WIPED.get() - before, 2, "it is in there twice");

        if is_there(&fonts, "你") {
            let before = WIPED.get();
            fonts.apart(&mut lacking, |fonts| shape(fonts, "你", &face));
            assert_eq!(asked(&fonts), 3);
            assert_eq!(WIPED.get() - before, 1);
        }
    }

    /// As it is typed, each character more is a layout.
    // Mutation checks: forget it from one layout to the next; keep it as the text is hidden.
    #[test]
    fn a_password_field_asks_once_for_what_no_font_has() {
        use crate::view::controller::Controller;
        use crate::view::{Kind, Prop, PropName, Props};
        use crate::widgets::password_entry::PasswordEntryC;
        use crate::widgets::{Headless, build_widget};
        let mut hx = Headless::new();
        hx.cx().fonts.fallbacks.answers = fonts().fallbacks.answers;
        let built = build_widget::<String>(Kind::PasswordEntry, &Props::default());
        let mut c = built.controller;
        let any: &mut dyn std::any::Any = c.as_mut();
        let field = any.downcast_mut::<PasswordEntryC>().expect("it");
        field.edit.set_visibility(true);
        for typed in ["", "a", "ab", "abc"] {
            let text = Prop::Str(format!("{}{typed}", nobodys(0)).into());
            let field: &mut dyn Controller<String> = c.as_mut();
            field.set_prop(&built.node, PropName::Text, &text, &mut hx.cx());
            field.measure((None, None), &mut hx.cx());
        }
        assert_eq!(asked(hx.cx().fonts), 1);
        assert_eq!(hx.cx().fonts.fallbacks.answers().lacking.0.len(), 0);
        let any: &mut dyn std::any::Any = c.as_mut();
        let field = any.downcast_mut::<PasswordEntryC>().expect("it");
        let before = WIPED.get();
        field.edit.set_visibility(false);
        field.edit.reshape(&mut hx.cx());
        assert_eq!(WIPED.get() - before, 2);
    }

    /// The layout of a password is wiped as well if another takes its place that is of the same text.
    // Mutation check: drop it as it is.
    #[test]
    fn a_layout_of_a_password_that_is_made_anew_is_wiped() {
        use crate::text::WIPED_LAYOUTS;
        use crate::widgets::Headless;
        use crate::widgets::edit::{Privacy, TextEditState};
        let mut hx = Headless::new();
        hx.cx().fonts.fallbacks.answers = fonts().fallbacks.answers;
        let node = crate::css::node::Node::new("entry");
        let mut edit = TextEditState::build(&node, "a你", Privacy::Password, &mut hx.cx());
        edit.set_visibility(true);
        let has_font = is_there(hx.cx().fonts, "你");
        hx.cx().fonts.fallbacks.answers().budget.left = 0;
        edit.reshape(&mut hx.cx());
        assert!(edit.layout.is_waiting());

        // Once there is time to look for its font.
        hx.cx().fonts.fallbacks.answers().budget.left = 1;
        let before = WIPED_LAYOUTS.get();
        edit.reshape(&mut hx.cx());
        assert_eq!(WIPED_LAYOUTS.get() - before, 1);
        assert_eq!(edit.layout.text(), "a你");
        assert!(!edit.layout.is_waiting());
        let boxes = edit.layout.lines[0].runs.iter();
        let is_drawn = boxes
            .flat_map(|run| glyphs(&run.shaped))
            .all(|it| it.1 != 0);
        assert_eq!(is_drawn, has_font);
        edit.reshape(&mut hx.cx());
        assert_eq!(WIPED_LAYOUTS.get() - before, 1, "it is kept");

        // In another font.
        let style = crate::text::tests::style_for("label { font-size: 31px; }");
        edit.layouts.restyle(&style);
        edit.reshape(&mut hx.cx());
        assert_eq!(WIPED_LAYOUTS.get() - before, 2);
        assert_eq!(edit.layout.text(), "a你");
    }

    /// fontconfig says that the font with pictures is the best one, where that is what is wanted.
    // Mutation check: look at the first font only.
    #[test]
    fn a_font_that_can_be_drawn_goes_before_a_better_one_that_cannot() {
        let mut fonts = fonts();
        let Some(mut face) = chinese(&mut fonts) else {
            return;
        };
        let emoji = fonts.match_face(&FontQuery {
            families: &[FontFamily::Named("Noto Color Emoji".into())],
            weight: 400.0,
            style: FontStyle::Normal,
            stretch: 100.0,
        });
        let emoji = emoji.expect("a font");
        let pictures = fonts.typeface(&emoji).expect("a typeface");
        if super::has_outlines(&pictures) || !super::has_all(&pictures, "😀") {
            eprintln!("SKIPPED: Noto Color Emoji is not installed, or has outlines");
            return;
        }
        let own = fonts.typeface(&face).expect("a typeface");
        if super::has_all(&own, "😀") || !is_outlined(&mut fonts, "😀") {
            eprintln!("SKIPPED: no other font has it, or that of the text does");
            return;
        }
        face.family = emoji.family;
        assert_ne!(glyphs(&shape(&mut fonts, "😀", &face))[0].1, 0);
    }

    /// A line has room for what is higher than its own font: marks on marks, and what goes over two
    /// lines. A Chinese name does not make it higher.
    // Mutation check: go by the font of the text.
    #[test]
    fn what_is_higher_than_the_line_is_not_cut_off() {
        let mut fonts = fonts();
        let style = TextStyle {
            size_px: 20.0,
            ..TextStyle::from_computed(&crate::css::computed::ComputedStyle::default())
        };
        let mut line = |text: &str| {
            let (wrap, ellipsize) = (WrapMode::None, Ellipsize::None);
            TextLayout::build(text, &style, &mut fonts, None, wrap, ellipsize)
        };
        let plain = line("Ag").size().1;
        let has = |text| is_there(&FontDatabase::new(), text);
        if has("你好") {
            assert_eq!(line("Ag 你好").size().1, plain);
        }
        // Tibetan, Thai, and the mark that repeats a word in Japanese.
        for text in ["བསྒྲུབས་ཧཱུྃ", "ที่ปั้นญี่ปุ่น", "〱"]
        {
            if !has(text) {
                continue;
            }
            let layout = line(&format!("Ag{text}"));
            let line = &layout.lines[0];
            assert!(text != "〱" || layout.size().1 > plain + 10.0);
            for run in line.runs.iter().flat_map(|run| &run.shaped.blobs) {
                for run in run.runs() {
                    for (glyph, at) in run.glyphs.iter().zip(&run.positions) {
                        let ink = run.font.glyph_bounds(*glyph);
                        assert!(line.baseline + at.y + ink.top >= -0.01, "{text}");
                        assert!(line.baseline + at.y + ink.bottom <= line.height + 0.01);
                    }
                }
            }
        }
    }

    /// Of these, some are only in a font with pictures, if there is one (`fonts-noto-color-emoji`).
    // Mutation check: take a font without outlines.
    #[test]
    fn an_emoji_is_drawn_or_a_box() {
        let mut fonts = fonts();
        if !is_there(&fonts, "😀") {
            return;
        }
        let face = face(&mut fonts);
        let text = shape(&mut fonts, "😀🎉👨\u{200d}👩\u{200d}👧", &face);
        let mut seen = 0;
        for run in text.blobs.iter().flat_map(|blob| blob.runs()) {
            for glyph in &run.glyphs {
                let is_drawn = run.font.glyph_path(*glyph).is_some_and(|it| !it.is_empty());
                seen += usize::from(is_drawn);
            }
        }
        assert!((3..=5).contains(&seen), "{seen}");
    }

    // Mutation checks: leave the parts in the order of the text; have a space end a part.
    #[test]
    fn words_from_right_to_left_stay_so_in_another_font() {
        let mut fonts = fonts();
        if !is_there(&fonts, "שלום עולם,") {
            return;
        }
        let Some(chinese) = chinese(&mut fonts) else {
            return;
        };
        let last = glyphs(&shape(&mut fonts, "עולם", &chinese));
        assert!(last.iter().all(|(_, glyph)| *glyph != 0));
        for (before, text) in [(0, "שלום עולם"), (0, "שלום, עולם"), (3, "ab שלום עולם")]
        {
            let drawn = glyphs(&shape(&mut fonts, text, &chinese));
            assert_eq!(drawn[before..before + 4], last, "{text}");
        }
    }

    #[test]
    fn a_large_font_is_mapped_and_the_same_as_when_it_is_read() {
        let mut fonts = fonts();
        let Some(chinese) = chinese(&mut fonts) else {
            return;
        };
        let mapped = super::Mapped::large(&chinese.path).expect("a large font");
        assert!(mapped.as_ref() == std::fs::read(&chinese.path).unwrap());
        assert!(load_typeface(&chinese.path, chinese.in_file()).is_some());
        assert!(super::Mapped::large(std::path::Path::new("/dev/null")).is_none());
    }
}
