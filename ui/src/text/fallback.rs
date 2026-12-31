//! Another font for what the font of a text has no glyph for, such as Chinese in a Latin one.
//!
//! Only a text that comes out of the shaper with a missing glyph gets here, so any other costs
//! nothing. It is cut where the font changes, and each part shaped with its own.

use std::ops::Range;
use std::path::{Path, PathBuf};
#[cfg(feature = "fontconfig")]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use skia_rs_safe::text::{Font, ShapedRun, Typeface};
use unicode_segmentation::UnicodeSegmentation as _;
use zeroize::Zeroize as _;

use super::{BoundedCache, FontDatabase, FontFace};

/// A font by its place: the file, and which one in there.
type Place = (PathBuf, u32);

/// The fonts that stood in for each, the last to be found at the end. All of the process share
/// them, and there is nothing in here of a text.
static FOUND: Mutex<Vec<(Place, Vec<FontFace>)>> = Mutex::new(Vec::new());

/// How many fonts are kept to stand in for one, and for how many.
const FOUND_MOST: usize = 16;

/// How often fontconfig has been asked, and may be: each answer leaves 2 KiB behind (see
/// [`MATCHED`](super::MATCHED)), and a text may have any character that there is. A handful is
/// asked for each script.
#[cfg(feature = "fontconfig")]
static ASKED: AtomicUsize = AtomicUsize::new(0);
#[cfg(feature = "fontconfig")]
const ASKED_MOST: usize = 2048;

/// How many characters of a cluster have to be in its font. More are drawn if they are.
const CLUSTER_MOST: usize = 8;

/// What no font has, of those that are installed, by the font that it was to be drawn with.
pub(super) struct Lacking(BoundedCache<(Place, String), ()>);

impl Default for Lacking {
    fn default() -> Self {
        Self(BoundedCache::new(256))
    }
}

impl Lacking {
    /// Have nothing left in memory of the texts.
    pub(super) fn wipe(self) {
        let keys = self.0.entries.into_keys().chain(self.0.order);
        keys.for_each(|mut key| key.1.zeroize());
    }
}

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
fn has_outlines(typeface: &Typeface) -> bool {
    let tables = [b"glyf", b"CFF ", b"CFF2"];
    tables.iter().any(|it| typeface.table(it).is_some())
}

impl FontDatabase {
    /// `runs` are `text` as it is shaped with `font`, which is that of `face`, and has not all of
    /// it: have the rest shaped with other fonts, if there are any that have it.
    pub(super) fn fall_back(
        &mut self,
        runs: &mut Vec<ShapedRun>,
        text: &str,
        face: &FontFace,
        font: &Font,
    ) {
        let Some(typeface) = self.typeface(face) else {
            return;
        };
        let mut parts = self.parts(text, face, &typeface);
        if parts.iter().all(|(_, other)| other.is_none()) {
            return;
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
                return;
            };
            shaped.extend(part.into_iter().map(|run| ShapedRun {
                start: range.start + run.start,
                end: range.start + run.end,
                ..run
            }));
        }
        *runs = shaped;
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
            let mut seen: String = seen.take(CLUSTER_MOST).collect();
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
        let found = || FOUND.lock().unwrap_or_else(PoisonError::into_inner);
        let known = found().iter().find(|it| it.0 == of).map(|it| it.1.clone());
        for known in known.into_iter().flatten() {
            let typeface = self.typeface(&known);
            if typeface.is_some_and(|it| has_all(&it, characters)) {
                return Some(known);
            }
        }
        let asked = (of, characters.to_owned());
        if self.lacking.0.get(&asked).is_some() {
            return None;
        }
        let answer = self.ask(face, typeface, characters).filter(|answer| {
            let typeface = self.typeface(answer);
            typeface.is_some_and(|it| has_outlines(&it) && has_all(&it, characters))
        });
        let Some(answer) = answer else {
            self.lacking.0.insert(asked, ());
            return None;
        };
        let mut found = found();
        let at = found.iter().position(|it| it.0 == asked.0);
        let at = at.unwrap_or_else(|| {
            if found.len() == FOUND_MOST {
                found.remove(0);
            }
            found.push((asked.0, Vec::new()));
            found.len() - 1
        });
        let known = &mut found[at].1;
        if known.len() == FOUND_MOST {
            known.remove(0);
        }
        known.push(answer.clone());
        Some(answer)
    }

    /// What fontconfig has for `characters` that goes best with `face`.
    #[cfg(feature = "fontconfig")]
    fn ask(&self, face: &FontFace, typeface: &Typeface, characters: &str) -> Option<FontFace> {
        use super::{FontQuery, FontStyle, fc_match};
        use crate::css::value::FontFamily;
        use skia_rs_safe::text::FontSlant;

        let fontconfig = self.fontconfig.as_ref()?;
        if ASKED.fetch_add(1, Ordering::Relaxed) >= ASKED_MOST {
            ASKED.store(ASKED_MOST, Ordering::Relaxed);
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
        fc_match(fontconfig, &query, characters)
    }

    #[cfg(not(feature = "fontconfig"))]
    fn ask(&self, _: &FontFace, _: &Typeface, _: &str) -> Option<FontFace> {
        None
    }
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
        // SAFETY: a new mapping, wherever there is room. A font is replaced by another file and
        // not written to, which every program that draws text relies on.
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

/// These need fonts with Chinese, such as those of `fonts-noto-cjk`, and with Hebrew.
#[cfg(all(test, feature = "fontconfig"))]
mod tests {
    use std::sync::atomic::Ordering;

    use super::{ASKED, ASKED_MOST, FOUND};
    use crate::css::value::{FontFamily, FontStyle, GenericFamily, Keyword};
    use crate::text::{
        Ellipsize, FontDatabase, FontFace, FontQuery, ShapeKey, ShapedText, TextLayout, TextStyle,
        WrapMode, load_typeface,
    };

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
        let mut fonts = FontDatabase::new();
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
        let mut fonts = FontDatabase::new();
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
        let mut fonts = FontDatabase::new();
        let face = face(&mut fonts);
        shape(&mut fonts, "Naïve café – 5 €\n", &face);
        assert_eq!(ASKED.load(Ordering::Relaxed), 0);
        assert!(FOUND.lock().unwrap().is_empty());
        for text in ["你", "你好", "世界", "a 界"] {
            shape(&mut fonts, text, &face);
        }
        assert_eq!(ASKED.load(Ordering::Relaxed), 1);
        shape(&mut FontDatabase::new(), "世", &face);
        assert_eq!(ASKED.load(Ordering::Relaxed), 1);
    }

    // Mutation checks: do not keep what is lacking; ask without end; let a password leave
    // what is lacking for it.
    #[test]
    fn what_no_font_has_is_asked_for_once_and_not_without_end() {
        let mut fonts = FontDatabase::new();
        let face = face(&mut fonts);
        let nobodys = |at: u32| char::from_u32(0x10_0000 + at).expect("for private use");
        for text in ["a", "b", "c"] {
            let text = shape(&mut fonts, &format!("{text}{}", nobodys(0)), &face);
            assert_eq!(glyphs(&text).last().expect("a box").1, 0);
        }
        assert_eq!(ASKED.load(Ordering::Relaxed), 1);
        assert_eq!(fonts.lacking.0.len(), 1);
        fonts.apart(|fonts| shape(fonts, &nobodys(1).to_string(), &face));
        let left: String = fonts
            .lacking
            .0
            .order
            .iter()
            .map(|it| it.1.as_str())
            .collect();
        assert_eq!(left, nobodys(0).to_string(), "a password left something");
        assert_eq!(ASKED.load(Ordering::Relaxed), 2);

        ASKED.store(ASKED_MOST, Ordering::Relaxed);
        shape(&mut fonts, &nobodys(2).to_string(), &face);
        assert_eq!(ASKED.load(Ordering::Relaxed), ASKED_MOST);
    }

    /// Of these, some are only in a font with pictures, if there is one (`fonts-noto-color-emoji`).
    // Mutation check: take a font without outlines.
    #[test]
    fn an_emoji_is_drawn_or_a_box() {
        let mut fonts = FontDatabase::new();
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
        let mut fonts = FontDatabase::new();
        let sans = face(&mut fonts);
        shape(&mut fonts, "你", &sans);
        let chinese = FOUND.lock().unwrap()[0].1[0].clone();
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
        let mut fonts = FontDatabase::new();
        let sans = face(&mut fonts);
        shape(&mut fonts, "你", &sans);
        let chinese = FOUND.lock().unwrap()[0].1[0].clone();
        let mapped = super::Mapped::large(&chinese.path).expect("a large font");
        assert!(mapped.as_ref() == std::fs::read(&chinese.path).unwrap());
        assert!(load_typeface(&chinese.path, chinese.in_file()).is_some());
        assert!(super::Mapped::large(std::path::Path::new("/dev/null")).is_none());
    }
}
