//! The text stack: `skia-rs-text` for shaping and rasterisation, with font
//! *discovery* behind [`FontDatabase`].
//!
//! [`FontDatabase::new`] matches through fontconfig
//! (`FcPattern`/`FcFontMatch`); [`FontDatabase::probe_only`] is the
//! fontconfig-free fallback, matching against a fixed candidate list, and is
//! what `new` degrades to when `FcInit` fails. Both present the same API.
//!
//! `font-feature-settings` and `font-variation-settings` reach [`ShapeKey`]
//! and stop there: nothing here hands them on to `skia-rs-text`'s
//! `Shaper`, so they are dropped there with a one-time warning rather than
//! silently ignored.
//!
//! What the face of a text has no glyph for is drawn with that of another font
//! (see [`fallback`]).

mod fallback;
pub(crate) use fallback::Lacking;
#[cfg(test)]
pub(crate) use fallback::is_higher_than_a_line;

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
#[cfg(feature = "fontconfig")]
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Once};
#[cfg(feature = "fontconfig")]
use std::sync::{LazyLock, Mutex};

use skia_rs_safe::canvas::Canvas;
use skia_rs_safe::core::Point;
use skia_rs_safe::paint::Paint;
use skia_rs_safe::text::{Font, ShapedRun as FontRun, Shaper, TextBlob, TextBlobBuilder, Typeface};

use zeroize::Zeroize;

use crate::css::computed::ComputedStyle;
use crate::css::registry::Prop;
use crate::css::value::{
    FeatureSetting, FontFamily, FontStyle, FontWeight, GenericFamily, Keyword, Length, LengthUnit,
    LineHeight, Rgba, Value, VariationSetting,
};
use crate::layout::Rect;
use icedtea_contract::notifications::tag_end;

/// Well-known UI sans-serif faces, in preference order.
pub const FONT_CANDIDATES: &[&str] = &[
    "/usr/share/fonts/Adwaita/AdwaitaSans-Regular.ttf",
    "/usr/share/fonts/cantarell/Cantarell-Regular.otf",
    "/usr/share/fonts/noto/NotoSans-Regular.ttf",
    "/usr/share/fonts/TTF/DejaVuSans.ttf",
    "/usr/share/fonts/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/liberation/LiberationSans-Regular.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
];

/// Measured extents of a laid-out string.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextMetrics {
    /// Total advance width in px.
    pub width: f32,
    /// Distance from the baseline to the top of the text, positive upward.
    pub ascent: f32,
    /// Distance from the baseline to the bottom of the text, positive downward.
    pub descent: f32,
    /// Recommended distance between successive baselines.
    pub line_height: f32,
}

/// One concrete font file, as fontconfig would name it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FontFace {
    /// Absolute path to the font file.
    pub path: PathBuf,
    /// Face index within a collection; 0 for a single-face file. In the upper
    /// half fontconfig has the instance of a variable font: see
    /// [`Self::in_file`].
    pub index: i32,
    /// The family name the face reports.
    pub family: String,
}

impl FontFace {
    /// Which face of its file this is, without the instance of a variable font
    /// in the upper half of `index`: the renderer has no use for that.
    fn in_file(&self) -> u32 {
        self.index as u32 & 0xFFFF
    }
}

/// What the cascade asks the database for: a face, which is the same at any
/// size, so the size is no part of it.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct FontQuery<'a> {
    /// `font-family`, in priority order.
    pub families: &'a [FontFamily],
    /// CSS `font-weight`, 1..1000.
    pub weight: f32,
    /// CSS `font-style`.
    pub style: FontStyle,
    /// CSS `font-stretch` as a percentage; 100.0 is normal.
    pub stretch: f32,
}

/// Everything that changes a shaped run.
#[derive(Clone, Debug, PartialEq)]
pub struct ShapeKey<'a> {
    /// The string, before `text-transform`.
    pub text: &'a str,
    /// The resolved face.
    pub face: &'a FontFace,
    /// Used `font-size` in px.
    pub size_px: f32,
    /// Used `letter-spacing` in px.
    pub letter_spacing_px: f32,
    /// `font-feature-settings` (dropped at the shaper -- see the module docs).
    pub features: &'a [FeatureSetting],
    /// `font-variation-settings` (dropped at the shaper).
    pub variations: &'a [VariationSetting],
    /// `text-transform`.
    pub transform: Keyword,
}

/// The owned form of a [`ShapeKey`], for the cache map.
///
/// `features`/`variations` are stored (as `(tag, bits)` pairs, so the
/// `f32` variation value stays `Hash`/`Eq`) even though this shaper stack
/// cannot honour them: when it can, the cache must not serve a run shaped
/// without them.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct OwnedShapeKey {
    text: String,
    face: FontFace,
    size_bits: u32,
    spacing_bits: u32,
    transform: Keyword,
    features: Vec<([u8; 4], i32)>,
    variations: Vec<([u8; 4], u32)>,
}

impl OwnedShapeKey {
    fn from_key(key: &ShapeKey<'_>) -> Self {
        Self {
            text: key.text.to_owned(),
            face: key.face.clone(),
            size_bits: key.size_px.to_bits(),
            spacing_bits: key.letter_spacing_px.to_bits(),
            transform: key.transform,
            features: key.features.iter().map(|f| (f.tag, f.value)).collect(),
            variations: key
                .variations
                .iter()
                .map(|v| (v.tag, v.value.to_bits()))
                .collect(),
        }
    }
}

/// A shaped run: its glyphs and its extents.
pub struct ShapedText {
    /// The positioned glyphs, relative to the baseline origin `(0, 0)`, so many together that
    /// little is drawn of a long line that does not show. None for an empty text.
    pub blobs: Vec<TextBlob>,
    /// The measured extents that layout sizes the run against.
    pub metrics: TextMetrics,
    /// The face the run was shaped with.
    pub face: FontFace,
    /// The size the run was shaped at.
    pub size_px: f32,
    /// How much of the ascent and the descent is for characters of another font, which are higher
    /// than the line that the text's own font has.
    higher: (f32, f32),
    /// How far each part of the text goes that is drawn as one, by the byte (of the text as it is
    /// transformed) at which it begins, in the order of the text, and how far from the left that is.
    advances: Vec<(usize, f32, f32)>,
}

/// How many glyphs are in one of [`ShapedText::blobs`] at most.
const BLOB_GLYPHS: usize = 256;

impl ShapedText {
    /// The extents with the line that the font of the text has, whatever is in the text.
    pub(crate) fn own_line(&self) -> TextMetrics {
        let (above, below) = self.higher;
        TextMetrics {
            ascent: self.metrics.ascent - above,
            descent: self.metrics.descent - below,
            line_height: self.metrics.line_height - above - below,
            ..self.metrics
        }
    }

    /// Draw what may show of it, the baseline beginning at `(x, y)`.
    pub fn draw(&self, canvas: &mut Canvas<'_>, x: f32, y: f32, paint: &Paint) {
        // A glyph may go further than its own place, but not by this much.
        let around = self.size_px * 2.0;
        let (above, below) = (self.metrics.ascent + around, self.metrics.descent + around);
        for blob in &self.blobs {
            let across = blob.bounds();
            let ink = Rect::new(
                x + across.left - around,
                y - above,
                across.width() + 2.0 * around,
                above + below,
            );
            if !canvas.quick_reject(&ink.to_skia()) {
                canvas.draw_text_blob(blob, x, y, paint);
            }
        }
    }

    /// How far the text goes up to each of `ends`, which are where its clusters end. What is one
    /// glyph for several of them, a ligature, is as wide for each.
    fn reach(&self, ends: &[(usize, usize)]) -> Vec<f32> {
        let mut out = Vec::with_capacity(ends.len());
        let mut x = 0.0f32;
        for (index, (_, advance, _)) in self.advances.iter().enumerate() {
            let next = self.advances.get(index + 1).map_or(usize::MAX, |it| it.0);
            let within = ends[out.len()..].iter().take_while(|end| end.1 <= next);
            let count = within.count();
            for part in 1..=count {
                out.push(x + advance * part as f32 / count as f32);
            }
            x += advance;
        }
        out.resize(ends.len(), x);
        if let Some(last) = out.last_mut() {
            // Summed up in the order that it is drawn in.
            *last = self.metrics.width.max(0.0);
        }
        out
    }
}

static FEATURES_WARNED: Once = Once::new();

/// From how many bytes on only the last text is kept as it is shaped: it is some 20 times as
/// large as the text, and there is a new one with every key.
const LONG_TEXT: usize = 4096;

/// A cache that never grows past `capacity`, evicting in insertion order.
///
/// The three caches on [`FontDatabase`] are keyed by things a stylesheet
/// controls -- a font query string, a font file path, a shaped run's text
/// and style -- so an unbounded `HashMap` is unbounded *by the theme*: a
/// long-lived UI that shapes many distinct labels (or a hostile `gtk.css`
/// that varies `font-size` per rule) would grow one forever. A hard cap with
/// oldest-first eviction bounds that without needing a reload signal.
///
/// Insertion order, not use order: a true LRU would have to touch the queue
/// on every hit, and these caches are read on every restyle. Re-inserting an
/// existing key replaces its value and keeps its original position, so a hot
/// entry can still be evicted -- the cost of that is one re-shape, which is
/// exactly what the cache was saving.
struct BoundedCache<K, V> {
    entries: HashMap<K, V>,
    order: VecDeque<K>,
    capacity: usize,
    /// What is done with a key that is not needed any more: one with a secret is wiped.
    dispose: fn(K),
}

impl<K: Clone + Eq + std::hash::Hash, V> BoundedCache<K, V> {
    fn new(capacity: usize) -> Self {
        Self::disposing(capacity, drop)
    }

    fn disposing(capacity: usize, dispose: fn(K)) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            capacity: capacity.max(1),
            dispose,
        }
    }

    fn get(&self, key: &K) -> Option<&V> {
        self.entries.get(key)
    }

    fn insert(&mut self, key: K, value: V) {
        if let Some(old) = self.entries.get_mut(&key) {
            *old = value;
            (self.dispose)(key);
            return;
        }
        self.entries.insert(key.clone(), value);
        self.order.push_back(key);
        while self.entries.len() > self.capacity {
            match self.order.pop_front() {
                Some(oldest) => self.remove(oldest),
                // Unreachable while `order` and `entries` agree; breaking
                // rather than looping keeps a bookkeeping bug from hanging
                // the UI thread.
                None => break,
            }
        }
    }

    /// `key` is not in `order` any more.
    fn remove(&mut self, key: K) {
        if let Some((same, _)) = self.entries.remove_entry(&key) {
            (self.dispose)(same);
        }
        (self.dispose)(key);
    }

    fn forget(&mut self, mut which: impl FnMut(&K) -> bool) {
        for key in std::mem::take(&mut self.order) {
            if which(&key) {
                self.remove(key);
            } else {
                self.order.push_back(key);
            }
        }
    }

    fn clear(&mut self) {
        self.forget(|_| true);
    }

    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// How many shaped runs [`FontDatabase`] keeps.
///
/// A window's worth of distinct labels, several times over: M2's widget tree
/// is one button, and even a full settings dialog shapes tens of runs, not
/// hundreds.
const SHAPE_CACHE_CAPACITY: usize = 256;

/// How many resolved font queries and loaded typefaces [`FontDatabase`]
/// keeps. A theme names a handful of families across a handful of weights
/// and styles; 64 is far above that and each entry is small.
const FACE_CACHE_CAPACITY: usize = 64;

/// The families of all fonts that are installed, each once and by its first name, in order. It
/// may take a while: every font is asked for its name.
#[must_use]
pub fn font_families() -> Vec<String> {
    #[cfg(feature = "fontconfig")]
    {
        let families = || {
            let fc = fontconfig::Fontconfig::new()?;
            let all = fontconfig::Pattern::new(&fc).ok()?;
            let mut names = fontconfig::ObjectSet::new(&fc).ok()?;
            names.add(fontconfig::FC_FAMILY).ok()?;
            let fonts = fontconfig::list_fonts(&all, Some(&names)).ok()?;
            let mut families: Vec<String> = Vec::new();
            for font in fonts.iter() {
                if let Ok(name) = font.get_string(fontconfig::FC_FAMILY) {
                    families.push(name.to_string());
                }
            }
            families.sort_by_key(|name| (name.to_lowercase(), name.clone()));
            families.dedup();
            Some(families)
        };
        families().unwrap_or_default()
    }
    #[cfg(not(feature = "fontconfig"))]
    {
        Vec::new()
    }
}

/// Font discovery, loading and shaping, with caches.
///
/// Single-threaded by construction: fontconfig's own objects are `!Send`
/// and `!Sync`, and one `Fontconfig` handle serves the whole UI thread.
pub struct FontDatabase {
    #[cfg(feature = "fontconfig")]
    fontconfig: Option<fontconfig::Fontconfig>,
    #[cfg(feature = "fontconfig")]
    matched: Arc<Matched>,
    typefaces: BoundedCache<(PathBuf, u32), Option<Arc<Typeface>>>,
    faces: BoundedCache<String, Option<FontFace>>,
    shapes: BoundedCache<OwnedShapeKey, Rc<ShapedText>>,
    fallbacks: fallback::Fallbacks,
    shaper: Shaper,
}

impl Default for FontDatabase {
    fn default() -> Self {
        Self::new()
    }
}

impl FontDatabase {
    /// The production database: `FcInit` once for this process, falling back
    /// to [`probe_only`](Self::probe_only) when it fails.
    ///
    /// The handle is never dropped-and-recreated: the `fontconfig` crate
    /// deliberately never calls `FcFini`, so one database should live for the
    /// lifetime of the UI thread.
    #[must_use]
    #[cfg(feature = "fontconfig")]
    pub fn new() -> Self {
        match fontconfig::Fontconfig::new() {
            Some(fc) => {
                tracing::debug!("fontconfig initialised");
                Self {
                    fontconfig: Some(fc),
                    matched: Arc::clone(&MATCHED),
                    typefaces: BoundedCache::new(FACE_CACHE_CAPACITY),
                    faces: BoundedCache::new(FACE_CACHE_CAPACITY),
                    shapes: BoundedCache::new(SHAPE_CACHE_CAPACITY),
                    fallbacks: fallback::Fallbacks::default(),
                    shaper: Shaper::new(),
                }
            }
            None => {
                tracing::warn!("FcInit failed; falling back to the FONT_CANDIDATES probe list");
                Self::probe_only()
            }
        }
    }

    /// With the `fontconfig` feature off there is nothing to initialise:
    /// this *is* [`probe_only`](Self::probe_only), which is also what
    /// `FontDatabase::new` degrades to when `FcInit` fails.
    #[must_use]
    #[cfg(not(feature = "fontconfig"))]
    pub fn new() -> Self {
        Self::probe_only()
    }

    /// The fontconfig-free database: M1's fixed [`FONT_CANDIDATES`] probe.
    ///
    /// This is the CI / stripped-container fallback, and what
    /// [`FontDatabase::new`] degrades to when `FcInit` fails.
    #[must_use]
    pub fn probe_only() -> Self {
        Self {
            #[cfg(feature = "fontconfig")]
            fontconfig: None,
            #[cfg(feature = "fontconfig")]
            matched: Arc::clone(&MATCHED),
            typefaces: BoundedCache::new(FACE_CACHE_CAPACITY),
            faces: BoundedCache::new(FACE_CACHE_CAPACITY),
            shapes: BoundedCache::new(SHAPE_CACHE_CAPACITY),
            fallbacks: fallback::Fallbacks::default(),
            shaper: Shaper::new(),
        }
    }

    /// Whether real fontconfig matching is in play.
    #[must_use]
    pub fn has_fontconfig(&self) -> bool {
        #[cfg(feature = "fontconfig")]
        {
            self.fontconfig.is_some()
        }
        #[cfg(not(feature = "fontconfig"))]
        {
            false
        }
    }

    /// Resolve `query` to a face, with `fc-match` parity when fontconfig is
    /// available (a later task wires that in) and the [`FONT_CANDIDATES`]
    /// probe otherwise.
    ///
    /// Cached per query, up to `FACE_CACHE_CAPACITY` entries; a query that
    /// resolves to nothing is cached as nothing, so a missing font costs one
    /// lookup, not one per restyle.
    pub fn match_face(&mut self, query: &FontQuery<'_>) -> Option<FontFace> {
        let key = match_cache_key(query);
        if let Some(cached) = self.faces.get(&key) {
            return cached.clone();
        }
        #[cfg(feature = "fontconfig")]
        let face = match self.fontconfig.as_ref() {
            // A fontconfig miss still falls through to the probe list: a
            // configured-but-empty fontconfig must not leave the UI textless.
            Some(fc) => {
                fc_match_once(&self.matched, fc, key.clone(), query).or_else(|| probe_face(query))
            }
            None => probe_face(query),
        };
        #[cfg(not(feature = "fontconfig"))]
        let face = probe_face(query);
        self.faces.insert(key, face.clone());
        face
    }

    /// The loaded typeface for `face`, cached by its place in the file up to
    /// `FACE_CACHE_CAPACITY` entries: the instances of a variable font are one.
    pub fn typeface(&mut self, face: &FontFace) -> Option<Arc<Typeface>> {
        let key = (face.path.clone(), face.in_file());
        if let Some(cached) = self.typefaces.get(&key) {
            return cached.clone();
        }
        let loaded = load_typeface(&key.0, key.1);
        self.typefaces.insert(key, loaded.clone());
        loaded
    }

    /// A `Font` for `face` at `size_px`.
    pub fn font(&mut self, face: &FontFace, size_px: f32) -> Option<Font> {
        let typeface = self.typeface(face)?;
        Some(Font::new(typeface, size_px))
    }

    /// x-height ÷ em for `face`, the `ex` unit's basis.
    ///
    /// Falls back to the CSS-recommended `0.5` when the face has no usable
    /// `x_height` (`LengthCtx::ex_ratio`'s documented default), and when the
    /// face cannot be loaded at all.
    pub fn ex_ratio(&mut self, face: &FontFace) -> f32 {
        const PROBE_SIZE: f32 = 100.0;
        let Some(font) = self.font(face, PROBE_SIZE) else {
            return 0.5;
        };
        let x_height = font.metrics().x_height;
        if x_height.is_finite() && x_height > 0.0 {
            x_height / PROBE_SIZE
        } else {
            0.5
        }
    }

    /// Have `lay_out` keep nothing in the cache, for a text that is a password: what it shapes is
    /// forgotten, and the text of that wiped. Only `lacking` has something of it after that.
    pub(crate) fn apart<T>(
        &mut self,
        lacking: &mut Lacking,
        lay_out: impl FnOnce(&mut FontDatabase) -> T,
    ) -> T {
        let own = BoundedCache::disposing(SHAPE_CACHE_CAPACITY, |mut key: OwnedShapeKey| {
            key.text.zeroize()
        });
        let kept = std::mem::replace(&mut self.shapes, own);
        let before = self.fallbacks.go_apart(Some(std::mem::take(lacking)));
        let laid_out = lay_out(self);
        *lacking = self.fallbacks.go_apart(before).unwrap_or_default();
        std::mem::replace(&mut self.shapes, kept).clear();
        laid_out
    }

    /// Whether there is a run in the cache with `text` in it.
    #[cfg(test)]
    pub(crate) fn has_shaped(&self, text: &str) -> bool {
        self.shapes.order.iter().any(|key| key.text.contains(text))
    }

    /// Shape and measure a run, cached.
    ///
    /// `text-transform` is applied first (it changes which characters
    /// exist), then the shaper runs, then `letter-spacing` is added after
    /// *every* glyph, including the last -- CSS 2.1's rule, so a trailing
    /// step is part of the measured width.
    ///
    /// A face that will not load yields an empty run rather than `None`: a
    /// missing font must not take the widget tree down with it.
    pub fn shape(&mut self, key: &ShapeKey<'_>) -> Rc<ShapedText> {
        if !key.features.is_empty() || !key.variations.is_empty() {
            FEATURES_WARNED.call_once(|| {
                tracing::warn!(
                    "font-feature-settings and font-variation-settings are computed but cannot \
                     reach the shaper; they are dropped"
                );
            });
        }

        let owned = OwnedShapeKey::from_key(key);
        if let Some(cached) = self.shapes.get(&owned) {
            let cached = Rc::clone(cached);
            (self.shapes.dispose)(owned);
            return cached;
        }

        let text = apply_text_transform(key.text, key.transform);
        let shaped = Rc::new(self.shape_uncached(&text, key));
        if let Cow::Owned(mut text) = text
            && self.fallbacks.are_apart()
        {
            text.zeroize();
        }
        if self.fallbacks.was_put_off() {
            // Whoever lays it out again finds a font for it, if there is one. See
            // `TextLayout::is_waiting`.
            (self.shapes.dispose)(owned);
            return shaped;
        }
        if owned.text.len() > LONG_TEXT {
            self.shapes.forget(|key| key.text.len() > LONG_TEXT);
        }
        self.shapes.insert(owned, Rc::clone(&shaped));
        shaped
    }

    fn shape_uncached(&mut self, text: &str, key: &ShapeKey<'_>) -> ShapedText {
        // Neither `Font::new` nor the shaper is documented against
        // non-finite or non-positive sizes; hostile CSS (`font-size:
        // calc(NaN)`, a negative computed length) must not reach either.
        let size_px = if key.size_px.is_finite() && key.size_px > 0.0 {
            key.size_px
        } else {
            0.0
        };
        let Some(font) = self.font(key.face, size_px) else {
            return ShapedText {
                higher: (0.0, 0.0),
                blobs: Vec::new(),
                metrics: TextMetrics {
                    width: 0.0,
                    ascent: 0.0,
                    descent: 0.0,
                    line_height: 0.0,
                },
                face: key.face.clone(),
                size_px,
                advances: Vec::new(),
            };
        };
        // `FontMetrics::ascent` is negative (above the baseline).
        let font_metrics = font.metrics();
        let spacing = if key.letter_spacing_px.is_finite() {
            key.letter_spacing_px
        } else {
            0.0
        };

        let mut runs = if text.is_empty() {
            None
        } else {
            self.shaper.shape_auto(text, &font)
        };
        let is_lacking = |run: &FontRun| run.glyphs.iter().any(|it| it.glyph_id.0 == 0);
        let (mut ascent, mut descent) = (-font_metrics.ascent, font_metrics.descent);
        let mut line_height = font_metrics.line_height();
        let mut higher = (0.0, 0.0);
        if let Some(whole) = runs.as_mut().filter(|runs| runs.iter().any(is_lacking)) {
            // Only what does not fit makes the line higher: one with a Chinese name is as high as
            // the others, and one with Tibetan is not cut off.
            let (above, below) = self.fall_back(whole, text, key.face, &font);
            higher = (
                (above - ascent).max(0.0).ceil(),
                (below - descent).max(0.0).ceil(),
            );
            ascent += higher.0;
            descent += higher.1;
            line_height += higher.0 + higher.1;
        }

        let mut blobs = Vec::new();
        let mut pen_x = 0.0f32;
        let mut any = false;
        let mut advances: Vec<(usize, f32, f32)> = Vec::new();
        if let Some(runs) = runs.as_ref() {
            for run in runs {
                let mut glyphs = Vec::with_capacity(run.glyphs.len());
                let mut positions = Vec::with_capacity(run.glyphs.len());
                for glyph in &run.glyphs {
                    glyphs.push(glyph.glyph_id.0);
                    positions.push(Point::new(pen_x + glyph.x_offset, glyph.y_offset));
                    advances.push((
                        run.start + glyph.cluster as usize,
                        glyph.x_advance + spacing,
                        pen_x,
                    ));
                    pen_x += glyph.x_advance + spacing;
                }
                any |= !glyphs.is_empty();
                let glyphs = glyphs.chunks(BLOB_GLYPHS);
                for (glyphs, positions) in glyphs.zip(positions.chunks(BLOB_GLYPHS)) {
                    let mut builder = TextBlobBuilder::new();
                    builder.add_positioned_run(&run.font, glyphs, positions);
                    blobs.extend(builder.build());
                }
            }
        }

        // Width comes from the shaper's advances when shaping succeeded (so
        // kerning and ligatures count), and from `Font::measure_text`'s
        // per-glyph `hmtx` sum otherwise -- M1's rule, unchanged.
        let width = if any {
            pen_x
        } else if text.is_empty() {
            0.0
        } else {
            let mut of = |x: f32, (at, ch): (usize, char)| {
                let advance = font.measure_text(ch.encode_utf8(&mut [0; 4])) + spacing;
                advances.push((at, advance, x));
                x + advance
            };
            text.char_indices().fold(0.0, &mut of)
        };
        // From right to left, the last is the first.
        advances.sort_by_key(|(at, ..)| *at);
        advances.dedup_by(|next, one| {
            let is_same = next.0 == one.0;
            if is_same {
                one.1 += next.1;
                one.2 = one.2.min(next.2);
            }
            is_same
        });

        ShapedText {
            blobs,
            higher,
            metrics: TextMetrics {
                width,
                ascent,
                descent,
                line_height,
            },
            face: key.face.clone(),
            size_px,
            advances,
        }
    }

    #[cfg(test)]
    fn match_cache_len(&self) -> usize {
        self.faces.len()
    }

    /// How many runs of text it keeps.
    pub fn shape_cache_len(&self) -> usize {
        self.shapes.len()
    }

    /// Drop every cached face, typeface and shaped run.
    ///
    /// What bounds them otherwise is their capacity (`SHAPE_CACHE_CAPACITY`,
    /// `FACE_CACHE_CAPACITY`). The lock screen calls this so that no answer
    /// that it has shown is kept, and tests to prove that an entry really was
    /// cached rather than recomputed.
    pub fn clear_caches(&mut self) {
        self.typefaces.clear();
        self.faces.clear();
        self.shapes.clear();
        self.fallbacks.forget();
        #[cfg(feature = "fontconfig")]
        self.matched
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

/// A stable string identity for a query — `FontFamily` is not `Hash` and the
/// numeric fields are floats, so [`FontDatabase::match_face`]'s cache is keyed
/// by this rather than by the query itself.
fn match_cache_key(query: &FontQuery<'_>) -> String {
    use std::fmt::Write as _;

    let mut key = String::new();
    for family in query.families {
        for name in family_names(family) {
            key.push_str(name);
            key.push('\u{1}');
        }
    }
    let _ = write!(
        key,
        "\u{2}{}\u{2}{}\u{2}{}",
        query.weight.to_bits(),
        css_style_to_fc_slant(query.style),
        query.stretch.to_bits()
    );
    key
}

/// The fontconfig family strings for one CSS family, in the order they should
/// be offered. `system-ui` is offered with `sans-serif` behind it because not
/// every fontconfig configuration aliases it.
fn family_names(family: &FontFamily) -> Vec<&str> {
    match family {
        FontFamily::Named(name) => vec![name.as_ref()],
        FontFamily::Generic(GenericFamily::Serif) => vec!["serif"],
        FontFamily::Generic(GenericFamily::SansSerif) => vec!["sans-serif"],
        FontFamily::Generic(GenericFamily::Monospace) => vec!["monospace"],
        FontFamily::Generic(GenericFamily::Cursive) => vec!["cursive"],
        FontFamily::Generic(GenericFamily::Fantasy) => vec!["fantasy"],
        FontFamily::Generic(GenericFamily::SystemUi) => vec!["system-ui", "sans-serif"],
    }
}

#[cfg(feature = "fontconfig")]
type Matched = Mutex<BoundedCache<String, Option<FontFace>>>;

/// What fontconfig has answered, for all windows: it reads its configuration once for the process.
/// Each start menu that opens has a new [`FontDatabase`], and each answer leaves 2 KiB behind, as
/// `font_match` of `fontconfig` 0.11.0 takes a reference to a pattern that is its own already.
#[cfg(feature = "fontconfig")]
static MATCHED: LazyLock<Arc<Matched>> =
    LazyLock::new(|| Arc::new(Mutex::new(BoundedCache::new(FACE_CACHE_CAPACITY))));

/// [`fc_match`], unless it was asked for `key` before.
#[cfg(feature = "fontconfig")]
fn fc_match_once(
    matched: &Matched,
    fc: &fontconfig::Fontconfig,
    key: String,
    query: &FontQuery<'_>,
) -> Option<FontFace> {
    let mut matched = matched.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(face) = matched.get(&key) {
        return face.clone();
    }
    let face = fc_match(fc, query);
    matched.insert(key, face.clone());
    face
}

/// One `FcPattern` carrying the whole family list in priority order plus
/// `FC_WEIGHT`/`FC_SLANT`/`FC_WIDTH`.
#[cfg(feature = "fontconfig")]
fn fc_pattern<'fc>(
    fc: &'fc fontconfig::Fontconfig,
    query: &FontQuery<'_>,
) -> Option<fontconfig::Pattern<'fc>> {
    let mut pattern = fontconfig::Pattern::new(fc).ok()?;
    for family in query.families {
        for name in family_names(family) {
            // A family with an embedded NUL cannot reach fontconfig; skip that
            // one name rather than abandoning the whole query.
            match CString::new(name) {
                Ok(value) => {
                    if let Err(error) = pattern.add_string(fontconfig::FC_FAMILY, &value) {
                        tracing::debug!(family = name, ?error, "FcPatternAddString failed");
                    }
                }
                Err(_) => tracing::debug!(family = name, "font family contains a NUL byte"),
            }
        }
    }
    let _ = pattern.add_integer(fontconfig::FC_WEIGHT, css_weight_to_fc(query.weight));
    let _ = pattern.add_integer(fontconfig::FC_SLANT, css_style_to_fc_slant(query.style));
    let _ = pattern.add_integer(fontconfig::FC_WIDTH, css_stretch_to_fc(query.stretch));
    Some(pattern)
}

/// The font that `found` is: everything is copied out of it.
#[cfg(feature = "fontconfig")]
fn fc_face(found: &fontconfig::Pattern<'_>) -> Option<FontFace> {
    let family = found
        .get_string(fontconfig::FC_FAMILY)
        .or_else(|_| found.name())
        .map(str::to_owned)
        .unwrap_or_default();
    Some(FontFace {
        path: PathBuf::from(found.filename().ok()?),
        index: found.face_index().unwrap_or(0),
        family,
    })
}

/// `FcFontMatch` for [`fc_pattern`] — the same path `fc-match` takes, so aliases, generic
/// families and user rules in `~/.config/fontconfig` are honoured without any special-casing here.
#[cfg(feature = "fontconfig")]
fn fc_match(fc: &fontconfig::Fontconfig, query: &FontQuery<'_>) -> Option<FontFace> {
    // `font_match` runs FcConfigSubstitute + FcDefaultSubstitute itself, and
    // the pattern it returns borrows this one.
    match fc_pattern(fc, query)?.font_match() {
        Ok(matched) => fc_face(&matched),
        Err(error) => {
            tracing::debug!(?error, "FcFontMatch found nothing");
            None
        }
    }
}

/// The no-fontconfig path: a named family that is itself a readable font file
/// wins (so tests can name a file directly), then M1's fixed
/// [`FONT_CANDIDATES`] list.
fn probe_face(query: &FontQuery<'_>) -> Option<FontFace> {
    for family in query.families {
        if let FontFamily::Named(name) = family {
            let path = Path::new(name.as_ref());
            if path.is_file()
                && let Some(face) = face_from_file(path)
            {
                return Some(face);
            }
        }
    }
    for candidate in FONT_CANDIDATES {
        if let Some(face) = face_from_file(Path::new(candidate)) {
            tracing::debug!(font = candidate, "probed UI typeface");
            return Some(face);
        }
    }
    tracing::warn!(
        candidates = FONT_CANDIDATES.len(),
        "no UI typeface found in the probe list"
    );
    None
}

/// Read and parse `path` just far enough to report its family name; the
/// [`Typeface`] itself is not kept here -- [`FontDatabase::typeface`] owns
/// that cache.
fn face_from_file(path: &Path) -> Option<FontFace> {
    let typeface = load_typeface(path, 0)?;
    Some(FontFace {
        path: path.to_path_buf(),
        index: 0,
        family: typeface.family_name().to_string(),
    })
}

/// Read a font file and parse the face `index` of it into a [`Typeface`],
/// with no caching.
fn load_typeface(path: &Path, index: u32) -> Option<Arc<Typeface>> {
    if let Some(data) = fallback::Mapped::large(path) {
        return Typeface::from_shared_data(Arc::new(data), index).map(Arc::new);
    }
    let data = std::fs::read(path).ok()?;
    Typeface::from_data_with_index(data, index).map(Arc::new)
}

/// Small kana → their full-size form, for `text-transform: full-size-kana`.
///
/// The hiragana and katakana small letters GTK's own `full-size-kana` covers;
/// the half-width katakana block is left alone (it is a *width* transform, not
/// a size one, and `full-width` handles it).
const FULL_SIZE_KANA: &[(char, char)] = &[
    ('ぁ', 'あ'),
    ('ぃ', 'い'),
    ('ぅ', 'う'),
    ('ぇ', 'え'),
    ('ぉ', 'お'),
    ('っ', 'つ'),
    ('ゃ', 'や'),
    ('ゅ', 'ゆ'),
    ('ょ', 'よ'),
    ('ゎ', 'わ'),
    ('ゕ', 'か'),
    ('ゖ', 'け'),
    ('ァ', 'ア'),
    ('ィ', 'イ'),
    ('ゥ', 'ウ'),
    ('ェ', 'エ'),
    ('ォ', 'オ'),
    ('ッ', 'ツ'),
    ('ャ', 'ヤ'),
    ('ュ', 'ユ'),
    ('ョ', 'ヨ'),
    ('ヮ', 'ワ'),
    ('ヵ', 'カ'),
    ('ヶ', 'ケ'),
];

/// Apply CSS `text-transform` to `text`.
///
/// This runs *before* shaping (as it does in GTK): the transform changes which
/// characters exist, so the shaper must see the transformed string, and the
/// result is what [`FontDatabase::shape`] caches.
///
/// A keyword that is not a `text-transform` value — including
/// [`Keyword::None`] — borrows the input unchanged.
#[must_use]
pub fn apply_text_transform(text: &str, transform: Keyword) -> Cow<'_, str> {
    match transform {
        Keyword::Uppercase => Cow::Owned(text.to_uppercase()),
        Keyword::Lowercase => Cow::Owned(text.to_lowercase()),
        Keyword::Capitalize => Cow::Owned(capitalize(text)),
        Keyword::FullWidth => Cow::Owned(text.chars().map(to_full_width).collect()),
        Keyword::FullSizeKana => Cow::Owned(text.chars().map(to_full_size_kana).collect()),
        _ => Cow::Borrowed(text),
    }
}

/// Upper-case the first letter of every word.
///
/// A word runs until anything that is neither alphanumeric nor an
/// apostrophe, which is what CSS Text's "first typographic letter unit of
/// each word" and Pango's own capitalisation come to in practice:
/// punctuation ends a word (`foo-bar` -> `Foo-Bar`, `(click)` ->
/// `(Click)`), an apostrophe does not (`don't` -> `Don't`, not `Don'T`).
///
/// An apostrophe only *continues* a word; it is not itself a letter unit,
/// so one at a word start does not consume the word-start slot. `'tis`
/// capitalises to `'Tis`, not to `'tis`.
fn capitalize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut is_first = first_letters();
    for ch in text.chars() {
        if is_first(ch) {
            out.extend(ch.to_uppercase());
        } else {
            out.push(ch);
        }
    }
    out
}

/// Whether each character, one after the other, is the first letter of a word.
fn first_letters() -> impl FnMut(char) -> bool {
    let mut at_word_start = true;
    move |ch| {
        if !continues_word(ch) {
            at_word_start = true;
            return false;
        }
        let is_first = at_word_start && ch.is_alphanumeric();
        at_word_start &= !is_first;
        is_first
    }
}

/// Where the grapheme clusters of `text` end in it, and in [`apply_text_transform`] of it.
fn cluster_ends(text: &str, transform: Keyword) -> Vec<(usize, usize)> {
    use unicode_segmentation::UnicodeSegmentation;
    let mut is_first = first_letters();
    let upper = |ch: char| ch.to_uppercase().map(char::len_utf8).sum();
    let mut length = |ch: char| match transform {
        Keyword::Uppercase => upper(ch),
        Keyword::Capitalize if is_first(ch) => upper(ch),
        Keyword::Lowercase => ch.to_lowercase().map(char::len_utf8).sum(),
        Keyword::FullWidth => to_full_width(ch).len_utf8(),
        Keyword::FullSizeKana => to_full_size_kana(ch).len_utf8(),
        _ => ch.len_utf8(),
    };
    let mut end = (0, 0);
    let clusters = text.graphemes(true).map(|cluster| {
        end.0 += cluster.len();
        end.1 += cluster.chars().map(&mut length).sum::<usize>();
        end
    });
    clusters.collect()
}

/// Whether `ch` continues the word it is in rather than ending it.
fn continues_word(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '\'' || ch == '\u{2019}'
}

/// Whether what follows `text` is in a word whose first letter `text` has, so
/// that [`capitalize`] has nothing to do there until the word is over.
fn ends_in_a_word(text: &str) -> bool {
    text.chars()
        .rev()
        .take_while(|ch| continues_word(*ch))
        .any(char::is_alphanumeric)
}

/// ASCII → the Halfwidth and Fullwidth Forms block; space → ideographic space.
fn to_full_width(ch: char) -> char {
    match ch {
        ' ' => '\u{3000}',
        '!'..='~' => char::from_u32(ch as u32 + 0xFEE0).unwrap_or(ch),
        _ => ch,
    }
}

fn to_full_size_kana(ch: char) -> char {
    FULL_SIZE_KANA
        .iter()
        .find_map(|&(small, full)| (small == ch).then_some(full))
        .unwrap_or(ch)
}

/// CSS `font-weight` (1..1000) → fontconfig `FC_WEIGHT`.
///
/// This is a table lookup with piecewise-linear interpolation, **not** a cast:
/// the two scales are not proportional (fontconfig's own
/// `FcWeightFromOpenType` table). `fc-match "DejaVu Sans:weight=200"` picks the
/// Bold face, which is CSS 700 — passing 700 straight through would ask for a
/// weight past extra-black.
const CSS_TO_FC_WEIGHT: &[(f32, f32)] = &[
    (100.0, 0.0),
    (200.0, 40.0),
    (300.0, 50.0),
    (350.0, 55.0),
    (380.0, 75.0),
    (400.0, 80.0),
    (500.0, 100.0),
    (600.0, 180.0),
    (700.0, 200.0),
    (800.0, 205.0),
    (900.0, 210.0),
    (1000.0, 215.0),
];

/// CSS `font-width`/`font-stretch` percentage → fontconfig `FC_WIDTH`.
const CSS_TO_FC_WIDTH: &[(f32, f32)] = &[
    (50.0, 50.0),
    (62.5, 63.0),
    (75.0, 75.0),
    (87.5, 87.0),
    (100.0, 100.0),
    (112.5, 113.0),
    (125.0, 125.0),
    (150.0, 150.0),
    (200.0, 200.0),
];

/// Piecewise-linear lookup over an ascending `(input, output)` table. Values
/// outside the table clamp to its ends rather than extrapolating.
fn interpolate_table(table: &[(f32, f32)], x: f32) -> f32 {
    let first = table[0];
    let last = table[table.len() - 1];
    if x <= first.0 {
        return first.1;
    }
    if x >= last.0 {
        return last.1;
    }
    for pair in table.windows(2) {
        let (x0, y0) = pair[0];
        let (x1, y1) = pair[1];
        if x <= x1 {
            let span = x1 - x0;
            if span <= 0.0 {
                return y1;
            }
            return y0 + (y1 - y0) * ((x - x0) / span);
        }
    }
    last.1
}

/// CSS `font-weight` → `FC_WEIGHT`. Non-finite input resolves to regular (80).
#[must_use]
pub fn css_weight_to_fc(w: f32) -> i32 {
    if !w.is_finite() {
        return 80;
    }
    interpolate_table(CSS_TO_FC_WEIGHT, w)
        .round()
        .clamp(0.0, 215.0) as i32
}

/// CSS `font-width`/`font-stretch` percentage → `FC_WIDTH`. Non-finite input
/// resolves to normal (100).
#[must_use]
pub fn css_stretch_to_fc(pct: f32) -> i32 {
    if !pct.is_finite() {
        return 100;
    }
    interpolate_table(CSS_TO_FC_WIDTH, pct)
        .round()
        .clamp(1.0, 400.0) as i32
}

/// CSS `font-style` → `FC_SLANT` (`ROMAN` 0, `ITALIC` 100, `OBLIQUE` 110).
///
/// `oblique 0deg` is upright text, so it maps to `ROMAN`; every other angle,
/// including a non-finite one, is oblique.
#[must_use]
pub fn css_style_to_fc_slant(s: FontStyle) -> i32 {
    match s {
        FontStyle::Normal => 0,
        FontStyle::Italic => 100,
        FontStyle::Oblique(degrees) if degrees.is_finite() && degrees.abs() < 0.5 => 0,
        FontStyle::Oblique(_) => 110,
    }
}

/// The computed text properties of one element, in the shape the font stack
/// consumes them.
///
/// Read once per restyle: [`TextStyle::query`] resolves the face and
/// [`TextStyle::shape_key`] shapes a label with it.
#[derive(Clone, Debug, PartialEq)]
pub struct TextStyle {
    /// `font-family`, in priority order.
    pub families: Rc<[FontFamily]>,
    /// `font-weight`, computed to an absolute 1..=1000.
    pub weight: f32,
    /// `font-style`.
    pub style: FontStyle,
    /// `font-width`, falling back to `font-stretch`, as a percentage.
    pub stretch: f32,
    /// `font-size`, in device pixels.
    pub size_px: f32,
    /// `letter-spacing`, in device pixels (`normal` is 0).
    pub letter_spacing_px: f32,
    /// `font-feature-settings`.
    pub features: Rc<[FeatureSetting]>,
    /// `font-variation-settings`.
    pub variations: Rc<[VariationSetting]>,
    /// `text-transform`.
    pub transform: Keyword,
    /// `line-height`, unresolved (it needs the face's metrics — see
    /// [`TextStyle::line_height_px`]).
    pub line_height: LineHeight,
}

impl TextStyle {
    /// Read the text properties out of a computed style.
    ///
    /// Values are read raw and matched on their variant rather than coerced,
    /// so a property that somehow holds the wrong shape falls back to its
    /// initial value instead of to a coerced nonsense number.
    #[must_use]
    pub fn from_computed(style: &ComputedStyle) -> TextStyle {
        let families = match style.raw(Prop::FontFamily) {
            Value::FontFamilies(list) => Rc::clone(list),
            _ => Rc::from(vec![FontFamily::Generic(GenericFamily::SansSerif)]),
        };
        // `bolder`/`lighter` are resolved against the parent's computed
        // weight by `ComputedStyle::resolve` (CSS Fonts 4 §2.2), so a weight
        // that reaches here is always absolute.
        let weight = match style.raw(Prop::FontWeight) {
            Value::FontWeight(FontWeight::Absolute(w)) if w.is_finite() => w.clamp(1.0, 1000.0),
            _ => 400.0,
        };
        let font_style = match style.raw(Prop::FontStyle) {
            Value::FontStyle(s) => *s,
            _ => FontStyle::Normal,
        };
        // GTK 4.22 registers `font-width` and `font-stretch` as two rows with
        // one grammar; the L4 name wins where it is set. "Set" is a question
        // about the cascade, not about the computed value -- an explicit
        // `font-width: normal` computes to the same 100% an unset one does,
        // and used to lose to `font-stretch: ultra-expanded`.
        let stretch = if style.is_specified(Prop::FontWidth) {
            stretch_percent(style.raw(Prop::FontWidth))
        } else {
            stretch_percent(style.raw(Prop::FontStretch))
        };
        let features = match style.raw(Prop::FontFeatureSettings) {
            Value::FontFeatures(list) => Rc::clone(list),
            _ => Rc::from(Vec::<FeatureSetting>::new()),
        };
        let variations = match style.raw(Prop::FontVariationSettings) {
            Value::FontVariations(list) => Rc::clone(list),
            _ => Rc::from(Vec::<VariationSetting>::new()),
        };
        TextStyle {
            families,
            weight,
            style: font_style,
            stretch,
            size_px: style.font_size_px(),
            letter_spacing_px: computed_px(style.raw(Prop::LetterSpacing)),
            features,
            variations,
            transform: match style.raw(Prop::TextTransform) {
                Value::Keyword(keyword) => *keyword,
                _ => Keyword::None,
            },
            line_height: match style.raw(Prop::LineHeight) {
                Value::LineHeight(line_height) => line_height.clone(),
                _ => LineHeight::Normal,
            },
        }
    }

    /// The font query for these properties.
    #[must_use]
    pub fn query(&self) -> FontQuery<'_> {
        FontQuery {
            families: &self.families,
            weight: self.weight,
            style: self.style,
            stretch: self.stretch,
        }
    }

    /// The shaping key for `text` on `face`.
    #[must_use]
    pub fn shape_key<'a>(&'a self, text: &'a str, face: &'a FontFace) -> ShapeKey<'a> {
        ShapeKey {
            text,
            face,
            size_px: self.size_px,
            letter_spacing_px: self.letter_spacing_px,
            features: &self.features,
            variations: &self.variations,
            transform: self.transform,
        }
    }

    /// `line-height` in device pixels. `normal` is the face's own line height;
    /// a number multiplies the computed `font-size`.
    #[must_use]
    pub fn line_height_px(&self, metrics: &TextMetrics) -> f32 {
        match self.line_height {
            LineHeight::Normal => metrics.line_height,
            LineHeight::Number(factor) if factor.is_finite() && factor >= 0.0 => {
                factor * self.size_px
            }
            LineHeight::Number(_) => metrics.line_height,
            // A `<percentage>` line-height resolves against the element's
            // own `font-size`. `ComputedStyle::resolve` does that now (H4),
            // so nothing that came through the cascade reaches this arm --
            // but `line_height` is a public field, and a hand-built
            // `TextStyle` carrying a percentage must not silently render as
            // `normal`, which is what happened before either fix: the
            // computed pass left the percentage alone and `absolute_px`
            // only accepts `Abs { unit: Px }`.
            LineHeight::Length(Length::Percent(fraction)) if fraction.is_finite() => {
                fraction.max(0.0) * self.size_px
            }
            LineHeight::Length(ref length) => absolute_px(length).unwrap_or(metrics.line_height),
        }
    }
}

/// A computed length as device pixels. Computed values are already resolved to
/// `px` (the contract's resolution order), so anything else is a bug upstream
/// and reads as 0 rather than as a guess.
fn computed_px(value: &Value) -> f32 {
    match value {
        Value::Length(length) => absolute_px(length).unwrap_or(0.0),
        Value::Number(number) if number.is_finite() => *number,
        _ => 0.0,
    }
}

fn absolute_px(length: &Length) -> Option<f32> {
    match length {
        Length::Abs {
            value,
            unit: LengthUnit::Px,
        } if value.is_finite() => Some(*value),
        _ => None,
    }
}

/// A computed `font-width`/`font-stretch` as a percentage. `Value::Percentage`
/// is a fraction (1.0 == 100%), per the value contract.
fn stretch_percent(value: &Value) -> f32 {
    match value {
        Value::Percentage(fraction) if fraction.is_finite() => fraction * 100.0,
        Value::Number(number) if number.is_finite() => *number,
        Value::Keyword(keyword) => match keyword {
            Keyword::UltraCondensed => 50.0,
            Keyword::ExtraCondensed => 62.5,
            Keyword::Condensed => 75.0,
            Keyword::SemiCondensed => 87.5,
            Keyword::SemiExpanded => 112.5,
            Keyword::Expanded => 125.0,
            Keyword::ExtraExpanded => 150.0,
            Keyword::UltraExpanded => 200.0,
            _ => 100.0,
        },
        _ => 100.0,
    }
}

/// How a paragraph that does not fit its width is shortened.
///
/// GTK's `PangoEllipsizeMode`. `None` lets the text overflow; the other three
/// replace a run of clusters with `…` at that end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ellipsize {
    /// Never shorten; overflow instead.
    None,
    /// Drop leading clusters.
    Start,
    /// Drop clusters from the middle.
    Middle,
    /// Drop trailing clusters.
    End,
}

/// How a paragraph that does not fit its width is broken.
///
/// GTK's `PangoWrapMode`: `Word` breaks only at UAX #14 opportunities,
/// `Char` breaks between any two grapheme clusters, `WordChar` prefers a word
/// break and falls back to a character break for a word wider than the line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WrapMode {
    /// Never break; overflow instead.
    None,
    /// Break at word boundaries only.
    Word,
    /// Break between grapheme clusters.
    Char,
    /// Word boundaries, falling back to clusters.
    WordChar,
}

/// How a stretch of a paragraph looks: the paragraph's own style, or that with
/// one [`MarkupSpan`] applied.
#[derive(Clone)]
struct Look {
    style: TextStyle,
    /// `None` when no face loaded.
    face: Option<FontFace>,
    /// `None`: whatever colour the layout is drawn in.
    color: Option<Rgba>,
    underline: bool,
    /// The font has no face of its own for this weight or slope (the match
    /// is the regular or upright one again), so that one is drawn heavier or
    /// slanted, as Pango does.
    embolden: bool,
    slant: bool,
}

/// A text and how each part of it looks: every measurement and every run of a
/// [`TextLayout`] goes through here, so that they agree.
struct Styled<'a> {
    text: &'a str,
    /// Each look, with the byte it ends at; the first starts at 0, the others
    /// where the one before ends, and the last ends with the text. At least
    /// one, however short the text.
    looks: Vec<(usize, Look)>,
    /// Under `text-transform: capitalize`, each look without it: for the rest
    /// of a word that starts in the piece or on the line before. Empty under
    /// any other.
    mid_word: Vec<Look>,
}

impl<'a> Styled<'a> {
    /// `spans` in order; one that overlaps the last, or is not on the text's
    /// char boundaries, is passed over.
    fn new(
        text: &'a str,
        spans: &[MarkupSpan],
        style: &TextStyle,
        fonts: &mut FontDatabase,
    ) -> Self {
        let own = Look::new(style.clone(), fonts);
        let mut looks = Vec::new();
        let mut at = 0;
        for span in spans {
            let std::ops::Range { start, end } = span.range;
            if start < at || end <= start || text.get(start..end).is_none() {
                continue;
            }
            if start > at {
                looks.push((start, own.clone()));
            }
            looks.push((end, Look::marked(span, style, fonts)));
            at = end;
        }
        if at < text.len() || looks.is_empty() {
            looks.push((text.len(), own));
        }
        let mid_word = match style.transform {
            Keyword::Capitalize => looks.iter().map(|(_, look)| look.uncapitalized()).collect(),
            _ => Vec::new(),
        };
        Styled {
            text,
            looks,
            mid_word,
        }
    }

    /// The look of the character at `byte`; past the end, of the last one.
    fn look(&self, byte: usize) -> &Look {
        let index = self.looks.partition_point(|(end, _)| *end <= byte);
        &self.looks[index.min(self.looks.len() - 1)].1
    }

    /// `range` cut where the look changes. Never empty: an empty range is one
    /// piece of no text, whose look still says how tall a line it makes.
    fn pieces(&self, range: std::ops::Range<usize>) -> Vec<(&'a str, &Look)> {
        let first = self.looks.partition_point(|(end, _)| *end <= range.start);
        let first = first.min(self.looks.len() - 1);
        let mut out = Vec::new();
        let mut at = range.start;
        for (index, (end, look)) in self.looks.iter().enumerate().skip(first) {
            let end = (*end).min(range.end);
            if end > at
                && let Some(plain) = self.mid_word.get(index)
                && ends_in_a_word(&self.text[..at])
            {
                let rest = &self.text[at..end];
                let word = rest.find(|ch| !continues_word(ch)).unwrap_or(rest.len());
                if word > 0 {
                    out.push((&rest[..word], plain));
                    at += word;
                }
            }
            if end > at {
                out.push((&self.text[at..end], look));
                at = end;
            }
            if at >= range.end {
                break;
            }
        }
        if out.is_empty() {
            out.push(("", self.look(range.start)));
        }
        out
    }

    /// The width of `range` on one line.
    fn width(&self, range: std::ops::Range<usize>, fonts: &mut FontDatabase) -> f32 {
        self.pieces(range)
            .into_iter()
            .map(|(piece, look)| look.width(piece, fonts))
            .sum()
    }
}

impl Look {
    /// `style` and nothing else.
    fn new(style: TextStyle, fonts: &mut FontDatabase) -> Self {
        let face = fonts.match_face(&style.query());
        // The same face of the same file is the same glyphs, whatever instance
        // of a variable font it is.
        let glyphs = |face: &FontFace| (face.path.clone(), face.in_file());
        let mut same_as = |other: TextStyle| {
            let other = fonts.match_face(&other.query());
            face.as_ref().map(glyphs) == other.as_ref().map(glyphs)
        };
        let embolden = style.weight >= 600.0
            && same_as(TextStyle {
                weight: 400.0,
                ..style.clone()
            });
        let slant = css_style_to_fc_slant(style.style) != 0
            && same_as(TextStyle {
                style: FontStyle::Normal,
                ..style.clone()
            });
        Look {
            style,
            face,
            color: None,
            underline: false,
            embolden,
            slant,
        }
    }

    /// The paragraph's `style` with `span` applied.
    fn marked(span: &MarkupSpan, style: &TextStyle, fonts: &mut FontDatabase) -> Self {
        let mut style = style.clone();
        if let Some(weight) = span.weight {
            // To the hundred, the steps fonts come in: each weight and slope
            // is a font match (a tenth of a millisecond) and an entry of a
            // small cache, and the markup, which may be anyone's, picks them.
            style.weight = (weight / 100.0).round().clamp(1.0, 10.0) * 100.0;
        }
        if span.italic {
            style.style = FontStyle::Italic;
        }
        if let Some(size) = span.size_px {
            style.size_px = size.min(style.size_px);
        }
        Look {
            color: span.color,
            underline: span.underline,
            ..Look::new(style, fonts)
        }
    }

    /// This look with the letters as they are.
    fn uncapitalized(&self) -> Self {
        let mut look = self.clone();
        look.style.transform = Keyword::None;
        look
    }

    /// Shape `text`, or an empty run if no face loaded.
    fn shape(&self, text: &str, fonts: &mut FontDatabase) -> Rc<ShapedText> {
        match self.face.as_ref() {
            Some(face) => fonts.shape(&self.style.shape_key(text, face)),
            None => Rc::new(ShapedText {
                higher: (0.0, 0.0),
                blobs: Vec::new(),
                metrics: TextMetrics {
                    width: 0.0,
                    ascent: self.style.size_px * 0.8,
                    descent: self.style.size_px * 0.2,
                    line_height: self.style.size_px * 1.2,
                },
                face: FontFace {
                    path: PathBuf::new(),
                    index: 0,
                    family: String::new(),
                },
                size_px: self.style.size_px,
                advances: Vec::new(),
            }),
        }
    }

    fn width(&self, text: &str, fonts: &mut FontDatabase) -> f32 {
        self.shape(text, fonts).metrics.width.max(0.0)
    }
}

/// What a line shows of its range: all of it, or its two ends with an ellipsis
/// between them (either may be empty).
struct Shown {
    head: std::ops::Range<usize>,
    /// `None` when nothing was cut.
    tail: Option<std::ops::Range<usize>>,
}

/// A stretch of a line in one look.
#[derive(Clone)]
struct ShapedRun {
    shaped: Rc<ShapedText>,
    /// Its left edge, from the line's.
    x: f32,
    width: f32,
    color: Option<Rgba>,
    underline: bool,
    embolden: bool,
    slant: bool,
}

/// One laid-out line of a [`TextLayout`].
#[derive(Clone)]
struct ShapedLine {
    /// Byte range of this line within the layout's own `text`.
    range: std::ops::Range<usize>,
    /// The shaped runs for `text[range]` (already ellipsized, if it was), left
    /// to right.
    runs: Vec<ShapedRun>,
    /// One entry per grapheme boundary in `range`, as
    /// `(byte offset in the layout's text, x advance from the line's left edge)`.
    /// The first entry is `(range.start, 0.0)` and the last
    /// `(range.end, line width)`, so a caret query is a lookup, never a reshape.
    carets: Vec<(usize, f32)>,
    /// Top of the line box, relative to the layout's origin.
    top: f32,
    /// Line box height.
    height: f32,
    /// Baseline offset from `top`.
    baseline: f32,
    /// Inked width.
    width: f32,
}

/// How far a face without an italic of its own leans, and how much heavier one
/// without a bold is drawn, in ems.
const SLANT: f32 = 0.2;
const EMBOLDEN: f32 = 1.0 / 24.0;

/// A wrapped, ellipsized, cursor-aware paragraph over [`FontDatabase::shape`].
///
/// M2's [`ShapedText`] is one run of one line. `TextLayout` is the multi-line,
/// editable-text layer every M3 widget that shows more than a fixed label needs:
/// `Label`'s wrapping and ellipsizing, `TextView`'s cursor and selection, and
/// the whole entry family's caret arithmetic. Caret positions are precomputed
/// at build time so [`TextLayout::caret_rect`] and [`TextLayout::byte_at`] can
/// take `&self` and never reach the font database again.
pub struct TextLayout {
    text: String,
    lines: Vec<ShapedLine>,
    width: f32,
    height: f32,
    /// The string each line actually shaped — the source text for a line that
    /// was not ellipsized, and the shortened form for one that was. Diagnostics
    /// and tests only; painting goes through the shaped runs.
    line_display: Vec<String>,
    is_waiting: bool,
}

#[cfg(test)]
thread_local! {
    /// How many paragraphs have been laid out.
    pub(crate) static LAYOUTS_BUILT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How many layouts were wiped.
    pub(crate) static WIPED_LAYOUTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How much wider than its room a text may be and still fit.
///
/// A text that is measured gets that width back as its room, but by way of the
/// box around it: with the padding and the border added, and taken off again.
/// In `f32` that can come out a little below what was measured.
const ROUNDING_PX: f32 = 1.0 / 64.0;

/// How a [`TextLayout`] fits the room it has.
#[derive(Clone, Copy, Debug)]
pub struct Fit {
    /// The available inline size; `None`, or one that is not finite and
    /// positive, means unbounded.
    pub width: Option<f32>,
    pub wrap: WrapMode,
    pub ellipsize: Ellipsize,
    /// The most lines (`GtkLabel:lines`): when the text breaks into more, the
    /// last allowed line takes the rest of its paragraph and is ellipsized, at
    /// its end whatever `ellipsize` says, as that is where the text goes on.
    /// `None` or `Some(0)`: no limit.
    pub max_lines: Option<usize>,
}

/// How one line of a [`TextLayout`] ends: its ellipsize mode, and whether
/// the ellipsis shows even though the line fits (a line limit dropped the
/// text after it).
#[derive(Clone, Copy)]
struct LineEnd {
    ellipsize: Ellipsize,
    force: bool,
}

/// The line below letters of `size` that stand on `baseline`, `across` from where to how wide.
fn underline(
    canvas: &mut Canvas<'_>,
    (x, width): (f32, f32),
    baseline: f32,
    size: f32,
    paint: &Paint,
) {
    let thick = (size / 14.0).round().max(1.0);
    let mut y = baseline + size * 0.1;
    // Between, it is as far below the letters wherever they are.
    if crate::scale::painting().as_whole().is_some() {
        y = y.round();
    }
    crate::scale::draw_line(canvas, &Rect::new(x, y, width, thick), paint);
}

impl ShapedLine {
    /// From where on and how wide the letters of `range` are, from left to right, of a line in one
    /// look. They are apart if some go from right to left.
    fn shown(&self, range: &std::ops::Range<usize>) -> Vec<(f32, f32)> {
        let Some(run) = self.runs.first() else {
            return Vec::new();
        };
        let advances = &run.shaped.advances;
        let mut parts = Vec::new();
        for (index, (at, advance, x)) in advances.iter().enumerate() {
            let from = self.range.start + at;
            let next = advances.get(index + 1);
            let to = next.map_or(self.range.end, |next| self.range.start + next.0);
            if from < range.end && to > range.start {
                parts.push((run.x + x, *advance));
            }
        }
        parts.sort_by(|one, other| one.0.total_cmp(&other.0));
        parts.dedup_by(|next, one: &mut (f32, f32)| {
            let is_beside = next.0 - (one.0 + one.1) < 0.1;
            if is_beside {
                one.1 = (next.0 + next.1 - one.0).max(one.1);
            }
            is_beside
        });
        parts
    }
}

impl TextLayout {
    /// Lay `text` out, all of it in `style`, in at most `width`.
    ///
    /// A face that will not load yields empty runs rather than a panic — a
    /// missing font must not take the widget tree down.
    pub fn build(
        text: &str,
        style: &TextStyle,
        fonts: &mut FontDatabase,
        width: Option<f32>,
        wrap: WrapMode,
        ellipsize: Ellipsize,
    ) -> Self {
        let fit = Fit {
            width,
            wrap,
            ellipsize,
            max_lines: None,
        };
        Self::build_marked(text, &[], style, fonts, fit)
    }

    /// [`TextLayout::build`], with `spans` of it styled as [`parse_markup`]
    /// found them, and with a line limit.
    pub fn build_marked(
        text: &str,
        spans: &[MarkupSpan],
        style: &TextStyle,
        fonts: &mut FontDatabase,
        fit: Fit,
    ) -> Self {
        #[cfg(test)]
        LAYOUTS_BUILT.with(|n| n.set(n.get() + 1));
        let Fit {
            wrap, ellipsize, ..
        } = fit;
        let limit = fit
            .width
            .filter(|w| w.is_finite() && *w > 0.0)
            .map(|w| w + ROUNDING_PX);
        let put_off = fonts.fallbacks.put_off();
        let styled = Styled::new(text, spans, style, fonts);
        let mut layout = TextLayout {
            text: text.to_owned(),
            lines: Vec::new(),
            width: 0.0,
            height: 0.0,
            line_display: Vec::new(),
            is_waiting: false,
        };

        // Paragraphs first: a hard newline always breaks, whatever `wrap` says.
        let mut para_start = 0usize;
        let mut pieces: Vec<std::ops::Range<usize>> = Vec::new();
        for (idx, ch) in text.char_indices() {
            if ch == '\n' {
                pieces.push(para_start..idx);
                para_start = idx + ch.len_utf8();
            }
        }
        pieces.push(para_start..text.len());

        let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
        for para in pieces {
            Self::break_paragraph(&styled, para, fonts, limit, wrap, &mut ranges);
        }

        let mut last_ellipsize = ellipsize;
        // Whether a line limit dropped text: the last line then ends in an
        // ellipsis even when it fits (the dropped text may be whole later
        // paragraphs, which no amount of width would have shown). Dropped
        // blank lines (a trailing newline, empty paragraphs) are no text: a
        // line that shows everything there is to read is not marked.
        let mut truncated = false;
        if let Some(max) = fit.max_lines.filter(|&m| m > 0)
            && ranges.len() > max
        {
            let start = ranges[max - 1].start;
            let para_end = text[start..].find('\n').map_or(text.len(), |i| start + i);
            truncated = !text[para_end..].trim().is_empty();
            ranges.truncate(max - 1);
            ranges.push(start..para_end);
            // The dropped text comes after this line, so its ellipsis goes
            // at its end whatever the label's own mode: eliding its start or
            // middle would hide shown text and mark nothing that was cut.
            last_ellipsize = Ellipsize::End;
        }

        let count = ranges.len();
        let mut top = 0.0f32;
        for (index, range) in ranges.into_iter().enumerate() {
            let last = index + 1 == count;
            let end = LineEnd {
                ellipsize: if last { last_ellipsize } else { ellipsize },
                force: last && truncated,
            };
            let (display, line) = Self::shape_line(&styled, range, fonts, limit, end, top);
            top += line.height;
            layout.width = layout.width.max(line.width);
            layout.line_display.push(display);
            layout.lines.push(line);
        }
        layout.height = top;
        layout.is_waiting = fonts.fallbacks.put_off() != put_off;
        layout
    }

    /// Shape one already-broken line and precompute its caret table, also
    /// returning the display string it was actually shaped from.
    fn shape_line(
        styled: &Styled<'_>,
        range: std::ops::Range<usize>,
        fonts: &mut FontDatabase,
        limit: Option<f32>,
        end: LineEnd,
        top: f32,
    ) -> (String, ShapedLine) {
        let shown = Self::ellipsize_line(styled, range.clone(), fonts, limit, end);
        let pieces = Self::pieces_shown(styled, &shown);
        let carets = Self::caret_table(&shown, &pieces, range.start, fonts);
        let mut line = ShapedLine {
            range,
            runs: Vec::with_capacity(pieces.len()),
            carets,
            top,
            height: 0.0,
            baseline: 0.0,
            width: 0.0,
        };
        for (piece, look) in &pieces {
            let shaped = look.shape(piece, fonts);
            let ascent = shaped.metrics.ascent.max(0.0);
            let descent = shaped.metrics.descent.max(0.0);
            let height = look.style.line_height_px(&shaped.metrics).max(0.0);
            let baseline = ((height - ascent - descent) / 2.0).max(0.0) + ascent;
            // The runs share a baseline, and the line has room for the most
            // any of them takes above and below it.
            if line.runs.is_empty() {
                (line.height, line.baseline) = (height, baseline);
            } else {
                let below = (line.height - line.baseline).max(height - baseline);
                line.baseline = line.baseline.max(baseline);
                line.height = line.baseline + below;
            }
            let width = shaped.metrics.width.max(0.0);
            line.runs.push(ShapedRun {
                shaped,
                x: line.width,
                width,
                color: look.color,
                underline: look.underline,
                embolden: look.embolden,
                slant: look.slant,
            });
            line.width += width;
        }
        let display = pieces.into_iter().map(|(piece, _)| piece).collect();
        (display, line)
    }

    /// The text of a line as it is shown, the ellipsis included, cut where the
    /// look changes. The ellipsis looks like what it follows, or at the start
    /// of a line like what it stands for.
    fn pieces_shown<'s>(styled: &'s Styled<'_>, shown: &Shown) -> Vec<(String, &'s Look)> {
        let owned = |range: &std::ops::Range<usize>| {
            styled
                .pieces(range.clone())
                .into_iter()
                .map(|(piece, look)| (piece.to_owned(), look))
        };
        let mut pieces: Vec<(String, &Look)> = owned(&shown.head).collect();
        let Some(tail) = &shown.tail else {
            return pieces;
        };
        if let Some((last, _)) = pieces.last_mut() {
            last.push_str(Self::ELLIPSIS);
        }
        for (piece, look) in owned(tail) {
            match pieces.last_mut() {
                Some((last, same)) if std::ptr::eq(*same, look) => last.push_str(&piece),
                _ if piece.is_empty() => {}
                _ => pieces.push((piece, look)),
            }
        }
        pieces
    }

    /// Total inked width and total height, in px.
    #[must_use]
    pub fn size(&self) -> (f32, f32) {
        (self.width, self.height)
    }

    /// Number of laid-out lines. Always at least 1.
    #[must_use]
    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    /// Have nothing of the text left in memory. There is nothing to draw any more.
    pub(crate) fn wipe(&mut self) {
        #[cfg(test)]
        WIPED_LAYOUTS.set(WIPED_LAYOUTS.get() + 1);
        self.text.zeroize();
        self.line_display.iter_mut().for_each(Zeroize::zeroize);
        self.lines.clear();
    }

    /// The source text this layout was built from.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The string line `index` actually shapes — the source text for a line
    /// that was not ellipsized, and the shortened form for one that was.
    /// Diagnostics and tests only; painting goes through the shaped runs.
    #[must_use]
    pub fn display_line(&self, index: usize) -> String {
        self.line_display.get(index).cloned().unwrap_or_default()
    }

    /// Draw every line, `origin` being the top-left of the layout's box.
    pub fn draw(&self, canvas: &mut Canvas<'_>, origin: (f32, f32), color: Rgba) {
        let (ox, oy) = (
            if origin.0.is_finite() { origin.0 } else { 0.0 },
            if origin.1.is_finite() { origin.1 } else { 0.0 },
        );
        let scale = crate::scale::painting();
        for line in &self.lines {
            let baseline = scale.baseline(oy + line.top + line.baseline);
            for run in &line.runs {
                let paint = crate::paint::fill_paint(run.color.unwrap_or(color));
                let (x, size) = (ox + run.x, run.shaped.size_px);
                if run.slant {
                    canvas.save();
                    // Lean around the baseline, which stays where it is.
                    canvas.translate(0.0, baseline);
                    canvas.skew(-SLANT, 0.0);
                    canvas.translate(0.0, -baseline);
                }
                run.shaped.draw(canvas, x, baseline, &paint);
                if run.embolden {
                    run.shaped
                        .draw(canvas, x + size * EMBOLDEN, baseline, &paint);
                }
                if run.slant {
                    canvas.restore();
                }
                if run.underline && run.width > 0.0 {
                    underline(canvas, (x, run.width), baseline, size, &paint);
                }
            }
        }
    }

    /// Draw a line below the letters of `range`, which are drawn from `origin` on.
    pub(crate) fn draw_underline(
        &self,
        canvas: &mut Canvas<'_>,
        origin: (f32, f32),
        color: Rgba,
        range: std::ops::Range<usize>,
    ) {
        let paint = crate::paint::fill_paint(color);
        for line in &self.lines {
            let Some(run) = line.runs.first() else {
                continue;
            };
            let top = origin.1 + line.top + line.baseline;
            let baseline = crate::scale::painting().baseline(top);
            for (x, width) in line.shown(&range) {
                let across = (origin.0 + x, width);
                underline(canvas, across, baseline, run.shaped.size_px, &paint);
            }
        }
    }

    /// The rectangles that the letters of `range` are seen in, line by line. Of a text that goes
    /// from right to left [`Self::selection_rects`] has others, as for the caret.
    pub(crate) fn shown_rects(&self, range: std::ops::Range<usize>) -> Vec<Rect> {
        let of = |line: &ShapedLine| {
            let (top, height) = (line.top, line.height);
            let parts = line.shown(&range).into_iter();
            parts.map(move |(x, width)| Rect::new(x, top, width, height))
        };
        self.lines.iter().flat_map(of).collect()
    }

    /// This with `text` for what is at `range`, of which only the paragraph is laid out.
    pub(crate) fn replaced(
        &self,
        range: std::ops::Range<usize>,
        text: &str,
        style: &TextStyle,
        fonts: &mut FontDatabase,
        (width, wrap): (Option<f32>, WrapMode),
    ) -> Self {
        let (before, after) = (&self.text[..range.start], &self.text[range.end..]);
        let start = before.rfind('\n').map_or(0, |at| at + 1);
        let rest = after.find('\n').unwrap_or(after.len());
        let end = range.end + rest;
        let paragraph = [&before[start..], text, &after[..rest]].concat();
        let paragraph = Self::build(&paragraph, style, fonts, width, wrap, Ellipsize::None);
        let first = self.lines.partition_point(|line| line.range.start < start);
        let next = self.lines.partition_point(|line| line.range.start <= end);

        let mut out = TextLayout {
            text: [before, text, after].concat(),
            lines: self.lines[..first].to_vec(),
            width: 0.0,
            height: 0.0,
            line_display: self.line_display[..first].to_vec(),
            is_waiting: self.is_waiting || paragraph.is_waiting,
        };
        let top = out.lines.last().map_or(0.0, |line| line.top + line.height);
        let moved = |line: &ShapedLine, by: &dyn Fn(usize) -> usize, top: f32| {
            let mut line = line.clone();
            line.range = by(line.range.start)..by(line.range.end);
            line.carets
                .iter_mut()
                .for_each(|caret| caret.0 = by(caret.0));
            line.top = top;
            line
        };
        let within = paragraph.lines.iter();
        out.lines
            .extend(within.map(|line| moved(line, &|at| at + start, top + line.top)));
        let mut top = top + paragraph.height;
        for line in &self.lines[next..] {
            let by = |at: usize| at - range.len() + text.len();
            out.lines.push(moved(line, &by, top));
            top += line.height;
        }
        out.line_display.extend(paragraph.line_display);
        out.line_display
            .extend_from_slice(&self.line_display[next..]);
        out.width = out
            .lines
            .iter()
            .fold(0.0, |most, line| line.width.max(most));
        out.height = top;
        out
    }

    /// Which line a caret at `byte` sits on. The end of a line, and a space or
    /// newline a break swallowed, belong to that line; where a break swallowed
    /// nothing, the byte is the next line's start. Clamped to the last line.
    #[must_use]
    pub fn line_of(&self, byte: usize) -> usize {
        self.lines
            .partition_point(|line| line.range.start <= byte)
            .saturating_sub(1)
    }

    /// Whether there are boxes in it only because no font could be looked for at the time. Who
    /// keeps layouts makes such a one anew as it is next asked for it, which is with the next
    /// layout of the window. No frame is asked for: until something else changes the boxes stay.
    pub(crate) fn is_waiting(&self) -> bool {
        self.is_waiting
    }

    /// How far down the letters stand that are on the line of `byte`.
    pub(crate) fn baseline(&self, byte: usize) -> f32 {
        let line = self.lines.get(self.line_of(byte));
        line.map_or(0.0, |line| line.top + line.baseline)
    }

    /// The caret rectangle for `byte`: a zero-width, line-box-tall sliver at
    /// the cluster boundary at or before `byte`.
    ///
    /// A `byte` inside a cluster snaps to that cluster's start, which is what
    /// every caret consumer wants — a caret never sits inside a grapheme.
    #[must_use]
    pub fn caret_rect(&self, byte: usize) -> Rect {
        let index = self.line_of(byte);
        let Some(line) = self.lines.get(index) else {
            return Rect::zero();
        };
        let mut x = 0.0f32;
        for &(at, advance) in &line.carets {
            if at <= byte {
                x = advance;
            } else {
                break;
            }
        }
        Rect::new(x, line.top, 0.0, line.height)
    }

    /// The byte offset nearest `point`, in the layout's own coordinate space.
    ///
    /// A point above the first line lands on byte 0, below the last on the end
    /// of the text; horizontally it snaps to the nearer of the two cluster
    /// boundaries it falls between, which is what a click in the right half of
    /// a glyph means.
    #[must_use]
    pub fn byte_at(&self, point: (f32, f32)) -> usize {
        let (x, y) = (
            if point.0.is_finite() { point.0 } else { 0.0 },
            if point.1.is_finite() { point.1 } else { 0.0 },
        );
        let Some(line) = self
            .lines
            .iter()
            .find(|line| y < line.top + line.height)
            .or_else(|| self.lines.last())
        else {
            return 0;
        };
        let mut best = line.carets.first().map_or(0, |entry| entry.0);
        let mut best_delta = f32::INFINITY;
        for &(at, advance) in &line.carets {
            let delta = (advance - x).abs();
            if delta < best_delta {
                best_delta = delta;
                best = at;
            }
        }
        best
    }

    /// One rectangle per line covered by `range`, top-first.
    ///
    /// An inverted or out-of-range `range` is clamped rather than rejected —
    /// selection ranges come from pointer drags and key repeats and must never
    /// panic.
    #[must_use]
    pub fn selection_rects(&self, range: std::ops::Range<usize>) -> Vec<Rect> {
        let start = range.start.min(range.end).min(self.text.len());
        let end = range.end.max(range.start).min(self.text.len());
        if start == end {
            return Vec::new();
        }
        let mut out = Vec::new();
        for line in &self.lines {
            let from = start.max(line.range.start);
            let to = end.min(line.range.end);
            if from >= to {
                continue;
            }
            let x0 = self.advance_in(line, from);
            let x1 = self.advance_in(line, to);
            out.push(Rect::new(x0, line.top, (x1 - x0).max(0.0), line.height));
        }
        out
    }

    /// x advance of `byte` within `line`, snapped to a cluster boundary.
    fn advance_in(&self, line: &ShapedLine, byte: usize) -> f32 {
        let mut x = 0.0f32;
        for &(at, advance) in &line.carets {
            if at <= byte {
                x = advance;
            } else {
                break;
            }
        }
        x
    }
}

impl TextLayout {
    /// Break one paragraph into line ranges that respect `limit`.
    ///
    /// `Word` breaks only at UAX #14 opportunities (`unicode_linebreak`), which
    /// is what Pango does; `Char` breaks between grapheme clusters; `WordChar`
    /// prefers a word break and falls back to clusters for a word that cannot
    /// fit a whole line on its own. Trailing whitespace at a break is dropped
    /// from the line's inked range, as Pango does, so a wrapped line's width is
    /// measured without it.
    fn break_paragraph(
        styled: &Styled<'_>,
        para: std::ops::Range<usize>,
        fonts: &mut FontDatabase,
        limit: Option<f32>,
        wrap: WrapMode,
        out: &mut Vec<std::ops::Range<usize>>,
    ) {
        let Some(limit) = limit.filter(|_| wrap != WrapMode::None) else {
            out.push(para);
            return;
        };
        let source = &styled.text[para.clone()];
        // The width of a part of `source` on a line of its own.
        let width_of = |fonts: &mut FontDatabase, start: usize, end: usize| {
            let end = start + source[start..end].trim_end().len();
            styled.width(para.start + start..para.start + end, fonts)
        };
        if source.is_empty() {
            out.push(para);
            return;
        }

        // Candidate break offsets, relative to `source`, ascending, always
        // ending at `source.len()`.
        let candidates: Vec<usize> = match wrap {
            WrapMode::None => unreachable!("guarded above"),
            WrapMode::Char => Self::cluster_breaks(source),
            WrapMode::Word | WrapMode::WordChar => unicode_linebreak::linebreaks(source)
                .map(|(offset, _)| offset)
                .collect(),
        };

        let mut start = 0usize;
        let mut last_fit: Option<usize> = None;
        for &candidate in &candidates {
            if candidate <= start {
                continue;
            }
            if width_of(fonts, start, candidate) <= limit {
                last_fit = Some(candidate);
                continue;
            }
            // A break that fits: take it, and measure this candidate against the
            // new line.
            if let Some(fit) = last_fit.take() {
                out.push(para.start + start..para.start + source[..fit].trim_end().len());
                start = fit;
                if width_of(fonts, start, candidate) <= limit {
                    last_fit = Some(candidate);
                    continue;
                }
            }
            // No break fits: the run from `start` is wider than a whole line.
            if wrap != WrapMode::WordChar {
                out.push(para.start + start..para.start + candidate);
                start = candidate;
                continue;
            }
            let end = start + source[start..candidate].trim_end().len();
            let word = para.start + start..para.start + end;
            let rest = Self::break_overlong(styled, word, fonts, limit, out) - para.start;
            // What is left of it is on a line that has room for more, and that
            // can break here.
            if rest < end {
                start = rest;
                last_fit = Some(candidate);
            } else {
                start = candidate;
            }
        }
        if start < source.len() || out.is_empty() {
            out.push(para.start + start..para.end);
        }
    }

    /// Emit cluster-broken lines for `piece`, which does not fit `limit` at
    /// any word boundary. Returns where the last line, not yet emitted,
    /// starts.
    fn break_overlong(
        styled: &Styled<'_>,
        piece: std::ops::Range<usize>,
        fonts: &mut FontDatabase,
        limit: f32,
        out: &mut Vec<std::ops::Range<usize>>,
    ) -> usize {
        let mut cursor = piece.start;
        let mut last_fit = cursor;
        for offset in Self::cluster_breaks(&styled.text[piece.clone()]) {
            let candidate = piece.start + offset;
            if styled.width(cursor..candidate, fonts) <= limit {
                last_fit = candidate;
                continue;
            }
            // Always consume at least one cluster, or this loops forever.
            let take = if last_fit > cursor {
                last_fit
            } else {
                candidate
            };
            out.push(cursor..take);
            cursor = take;
            last_fit = cursor;
        }
        cursor
    }

    /// Grapheme-cluster boundaries of `s`, ascending, ending at `s.len()`.
    fn cluster_breaks(s: &str) -> Vec<usize> {
        use unicode_segmentation::UnicodeSegmentation;
        let mut out = Vec::new();
        let mut byte = 0usize;
        for cluster in s.graphemes(true) {
            byte += cluster.len();
            out.push(byte);
        }
        if out.last() != Some(&s.len()) {
            out.push(s.len());
        }
        out
    }

    /// The character Pango and GTK use for every ellipsis.
    const ELLIPSIS: &'static str = "\u{2026}";

    /// Shorten `range` to `limit` at the end named by `end.ellipsize`.
    fn ellipsize_line(
        styled: &Styled<'_>,
        range: std::ops::Range<usize>,
        fonts: &mut FontDatabase,
        limit: Option<f32>,
        end: LineEnd,
    ) -> Shown {
        let whole = Shown {
            head: range.clone(),
            tail: None,
        };
        // `force`: the text goes on past this line (a line limit dropped
        // some), so the ellipsis shows even when the line fits, and even
        // with no width limit at all.
        let limit = limit.or(end.force.then_some(f32::INFINITY));
        let Some(limit) = limit.filter(|_| end.ellipsize != Ellipsize::None) else {
            return whole;
        };
        if !end.force {
            if styled.width(range.clone(), fonts) <= limit {
                return whole;
            }
            // Wrapping leaves the white space at the end of a paragraph out of
            // its width too.
            let seen = range.start..range.start + styled.text[range.clone()].trim_end().len();
            if styled.width(seen.clone(), fonts) <= limit {
                return Shown {
                    head: seen,
                    tail: None,
                };
            }
        }

        let (first, last) = (range.start, range.end);
        let clusters: Vec<usize> = Self::cluster_breaks(&styled.text[range])
            .into_iter()
            .map(|offset| first + offset)
            .collect();
        // Room for the widest ellipsis any look on the line makes: which one
        // it takes depends on where the cut falls.
        let ellipsis = styled
            .pieces(first..last)
            .into_iter()
            .map(|(_, look)| look.width(Self::ELLIPSIS, fonts))
            .fold(0.0, f32::max);
        // Even the ellipsis may not fit; it shows alone rather than nothing,
        // which is what GTK renders.
        let budget = limit - ellipsis;
        let mut width = |range: std::ops::Range<usize>| styled.width(range, fonts);

        let (mut head, mut tail) = (first, last);
        match end.ellipsize {
            Ellipsize::None => unreachable!("guarded above"),
            Ellipsize::End => {
                for &offset in &clusters {
                    if width(first..offset) > budget {
                        break;
                    }
                    head = offset;
                }
            }
            Ellipsize::Start => {
                for &offset in clusters.iter().rev() {
                    if width(offset..last) > budget {
                        break;
                    }
                    tail = offset;
                }
            }
            Ellipsize::Middle => loop {
                let next_head = clusters.iter().copied().find(|&o| o > head);
                let next_tail = clusters.iter().rev().copied().find(|&o| o < tail);
                let (Some(h), Some(t)) = (next_head, next_tail) else {
                    break;
                };
                if h > t || width(first..h) + width(t..last) > budget {
                    break;
                }
                (head, tail) = (h, t);
                // Grow the tail once more before the next head, so both ends
                // grow evenly.
                if let Some(t) = clusters.iter().rev().copied().find(|&o| o < tail)
                    && t >= head
                    && width(first..head) + width(t..last) <= budget
                {
                    tail = t;
                }
            },
        }
        Shown {
            head: first..head,
            tail: Some(tail..last),
        }
    }

    /// One `(byte, x)` pair per grapheme boundary of a line as `shown`, in the
    /// `pieces` it is drawn in.
    ///
    /// The bytes always point back into the *source* text, the line starting
    /// at `base`: a caret query on an ellipsized label must land on a real
    /// byte offset, never inside the ellipsis. Clusters swallowed by the
    /// ellipsis collapse onto where it was put.
    ///
    /// They are of the pieces as they are shaped: to shape each prefix would take minutes for a
    /// long line.
    fn caret_table(
        shown: &Shown,
        pieces: &[(String, &Look)],
        base: usize,
        fonts: &mut FontDatabase,
    ) -> Vec<(usize, f32)> {
        let head = shown.head.len();
        let source = |byte: usize| match &shown.tail {
            Some(tail) if byte >= head + Self::ELLIPSIS.len() => {
                tail.start + (byte - head - Self::ELLIPSIS.len())
            }
            _ => shown.head.start + byte.min(head),
        };
        let mut out = vec![(base, 0.0f32)];
        // Where the piece starts, in the text shown and on the line.
        let (mut start, mut x) = (0usize, 0.0f32);
        for (piece, look) in pieces {
            let ends = cluster_ends(piece, look.style.transform);
            let shaped = look.shape(piece, fonts);
            for (end, reach) in ends.iter().zip(shaped.reach(&ends)) {
                out.push((source(start + end.0), x + reach));
            }
            start += piece.len();
            x += shaped.metrics.width.max(0.0);
        }
        out
    }
}

impl TextLayout {
    /// [`step::next_grapheme`] in the text of this layout.
    #[must_use]
    pub fn next_grapheme(&self, byte: usize) -> usize {
        step::next_grapheme(&self.text, byte)
    }

    /// [`step::prev_grapheme`] in the text of this layout.
    #[must_use]
    pub fn prev_grapheme(&self, byte: usize) -> usize {
        step::prev_grapheme(&self.text, byte)
    }

    /// [`step::next_word`] in the text of this layout.
    #[must_use]
    pub fn next_word(&self, byte: usize) -> usize {
        step::next_word(&self.text, byte)
    }

    /// [`step::prev_word`] in the text of this layout.
    #[must_use]
    pub fn prev_word(&self, byte: usize) -> usize {
        step::prev_word(&self.text, byte)
    }
}

/// Where the caret goes in a text, by its bytes. Of a text that was not laid out yet as well.
pub mod step {
    /// The cluster boundary after `byte`. Clamped to the end of the text; a
    /// `byte` inside a cluster moves to the end of that cluster.
    #[must_use]
    pub fn next_grapheme(text: &str, byte: usize) -> usize {
        use unicode_segmentation::UnicodeSegmentation;
        let byte = byte.min(text.len());
        for (offset, cluster) in text.grapheme_indices(true) {
            if offset + cluster.len() > byte {
                return offset + cluster.len();
            }
        }
        text.len()
    }

    /// The cluster boundary before `byte`. Clamped to 0; a `byte` inside a
    /// cluster moves to the start of that cluster.
    #[must_use]
    pub fn prev_grapheme(text: &str, byte: usize) -> usize {
        use unicode_segmentation::UnicodeSegmentation;
        let byte = byte.min(text.len());
        let mut previous = 0usize;
        for (offset, cluster) in text.grapheme_indices(true) {
            if offset >= byte {
                break;
            }
            if offset + cluster.len() >= byte {
                return offset;
            }
            previous = offset;
        }
        previous
    }

    /// The start of the next word after `byte` — where `Ctrl+Right` lands.
    ///
    /// GTK moves to the *start* of the following word, not the end of the
    /// current one, so trailing whitespace is consumed with the move.
    #[must_use]
    pub fn next_word(text: &str, byte: usize) -> usize {
        use unicode_segmentation::UnicodeSegmentation;
        let byte = byte.min(text.len());
        let mut seen_current = false;
        for (offset, word) in text.split_word_bound_indices() {
            if offset < byte {
                continue;
            }
            let is_word = word.chars().any(|c| !c.is_whitespace());
            if !is_word {
                continue;
            }
            if offset > byte || seen_current {
                return offset;
            }
            seen_current = true;
        }
        text.len()
    }

    /// The start of the word at or before `byte` — where `Ctrl+Left` lands.
    #[must_use]
    pub fn prev_word(text: &str, byte: usize) -> usize {
        use unicode_segmentation::UnicodeSegmentation;
        let byte = byte.min(text.len());
        let mut best = 0usize;
        for (offset, word) in text.split_word_bound_indices() {
            if offset >= byte {
                break;
            }
            if word.chars().any(|c| !c.is_whitespace()) {
                best = offset;
            }
        }
        best
    }
}

/// One attributed run of a text, as [`MarkupRuns`] collects them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MarkupSpan {
    /// Byte range in the plain text.
    pub range: std::ops::Range<usize>,
    /// `<b>` (700) or `<span weight="…">`, whichever is the inner one,
    /// 1..=1000.
    pub weight: Option<f32>,
    /// `<i>` was open over this run.
    pub italic: bool,
    /// `<u>` or `<a>` was open over this run.
    pub underline: bool,
    /// `<span foreground="…">`.
    pub color: Option<Rgba>,
    /// `<span size="…">`, in px. Drawn no larger than the paragraph's own
    /// size: markup comes from elsewhere, and a line's height is the layout's
    /// to say (a card's bounds how many fit on screen).
    pub size_px: Option<f32>,
    /// Where the `<a>` over this run leads, as its `href` reads with the
    /// entities decoded; empty if it does not say.
    pub link: Option<Rc<str>>,
}

impl MarkupSpan {
    /// Put `inner`'s look on top of this one's.
    fn add(&mut self, inner: &MarkupSpan) {
        self.weight = inner.weight.or(self.weight);
        self.italic |= inner.italic;
        self.underline |= inner.underline;
        self.color = inner.color.or(self.color);
        self.size_px = inner.size_px.or(self.size_px);
        if inner.link.is_some() {
            self.link.clone_from(&inner.link);
        }
    }

    /// Whether `other` looks the same, wherever it is.
    fn looks_like(&self, other: &MarkupSpan) -> bool {
        let at = |span: &MarkupSpan| MarkupSpan {
            range: 0..0,
            ..span.clone()
        };
        at(self) == at(other)
    }
}

/// The tags that change how text looks.
const STYLE_TAGS: [&str; 5] = ["b", "i", "u", "a", "span"];

/// How deep [`MarkupRuns`] nests before it stops styling: markup is a string
/// that an application's model or another process supplies.
const MARKUP_MAX_DEPTH: usize = 64;

static MARKUP_WARNED: Once = Once::new();

/// The weight of `<b>`.
const BOLD: f32 = 700.0;

/// A text and its looks, built up tag by tag by whoever reads the markup
/// ([`parse_markup`], or an application with rules of its own for what is
/// one).
///
/// A closing tag ends the innermost open one of its name and no other, so
/// tags that overlap (`<b>x<i>y</b>z</i>`) each cover what they enclose. The
/// spans are in order, do not overlap, and are never empty.
#[derive(Debug, Default)]
pub struct MarkupRuns {
    text: String,
    spans: Vec<MarkupSpan>,
    /// The open tags, by their place in [`STYLE_TAGS`], and what each adds.
    open: Vec<(usize, MarkupSpan)>,
    /// How many tags of each name are open past [`MARKUP_MAX_DEPTH`]. While
    /// any is, no more are taken, so these are always the innermost.
    ignored: [usize; STYLE_TAGS.len()],
    /// All of `open`, added up.
    look: MarkupSpan,
    /// Where the run with this look began.
    start: usize,
}

impl MarkupRuns {
    /// The text so far.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn push(&mut self, c: char) {
        self.text.push(c);
    }

    /// Start the element `name`. `false` for one that does not change how
    /// text looks (or is too deep): it does nothing.
    pub fn open(&mut self, name: &str, attributes: &str) -> bool {
        let Some(tag) = STYLE_TAGS.iter().position(|known| *known == name) else {
            return false;
        };
        if self.open.len() == MARKUP_MAX_DEPTH || self.ignored.iter().any(|n| *n > 0) {
            self.ignored[tag] += 1;
            return false;
        }
        let mut adds = MarkupSpan::default();
        match name {
            "b" => adds.weight = Some(BOLD),
            "i" => adds.italic = true,
            "u" => adds.underline = true,
            "a" => {
                let href = markup_attributes(attributes)
                    .find(|(name, _)| name.eq_ignore_ascii_case("href"))
                    .map_or("", |(_, value)| value);
                adds.underline = true;
                adds.link = Some(Rc::from(decode_entities(href)));
            }
            _ => apply_span_attrs(attributes, &mut adds),
        }
        self.end_run();
        self.look.add(&adds);
        self.open.push((tag, adds));
        true
    }

    /// End the innermost open element `name`. `false` if there is none.
    pub fn close(&mut self, name: &str) -> bool {
        let Some(tag) = STYLE_TAGS.iter().position(|known| *known == name) else {
            return false;
        };
        if self.ignored[tag] > 0 {
            self.ignored[tag] -= 1;
            return true;
        }
        let Some(at) = self.open.iter().rposition(|(open, _)| *open == tag) else {
            return false;
        };
        self.end_run();
        self.open.remove(at);
        self.look = MarkupSpan::default();
        for (_, adds) in &self.open {
            self.look.add(adds);
        }
        true
    }

    /// The text and its spans.
    #[must_use]
    pub fn finish(mut self) -> (String, Vec<MarkupSpan>) {
        self.end_run();
        (self.text, self.spans)
    }

    fn end_run(&mut self) {
        let range = self.start..self.text.len();
        self.start = range.end;
        if range.is_empty() || self.look == MarkupSpan::default() {
            return;
        }
        match self.spans.last_mut() {
            Some(last) if last.range.end == range.start && last.looks_like(&self.look) => {
                last.range.end = range.end;
            }
            _ => self.spans.push(MarkupSpan {
                range,
                ..self.look.clone()
            }),
        }
    }
}

/// A tag as it is written, whatever its name: see [`read_tag`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tag<'a> {
    /// As written: names are matched whatever their case.
    pub name: &'a str,
    /// All between the name and the `>`, for [`markup_attributes`].
    pub attributes: &'a str,
    /// `</b>`.
    pub closing: bool,
    /// `<b/>`: it ends where it starts, so nothing is inside it.
    pub empty: bool,
}

/// The tag that `s` starts with, and its length. `None` if it starts with
/// none, and then its `<` is a character like any other.
///
/// The one place that says what a tag is, for [`parse_markup`] as for
/// whoever reads markup by rules of its own. It has a name right behind the
/// `<` (or `</`), of letters and digits, and of `-`, `:` and `_` between them,
/// and ends where [`tag_end`] says. So `x < 5 and y > 3` has none, nor has
/// `<ann@example.org>` or `<https://example.org>`.
#[must_use]
pub fn read_tag(s: &str) -> Option<(Tag<'_>, usize)> {
    let inside = s.strip_prefix('<')?;
    let closing = inside.starts_with('/');
    let named = &inside[usize::from(closing)..];
    if !named.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return None;
    }
    let end = tag_end(inside)?;
    let tag = &inside[usize::from(closing)..end];
    let bytes = tag.as_bytes();
    let in_name = |at: usize| {
        let alphanumeric = |at: usize| bytes.get(at).is_some_and(u8::is_ascii_alphanumeric);
        alphanumeric(at) || (matches!(bytes[at], b'-' | b':' | b'_') && alphanumeric(at + 1))
    };
    let name = (0..bytes.len()).take_while(|&at| in_name(at)).count();
    let (name, attributes) = tag.split_at(name);
    if !(attributes.is_empty() || attributes.starts_with(|c: char| c == '/' || c.is_whitespace())) {
        return None;
    }
    // In `<a href=x/>` the slash is the value's, which has no quotes to end
    // before it.
    let empty = !closing
        && attributes.strip_suffix('/').is_some_and(|before| {
            before.is_empty()
                || before.ends_with(|c: char| c.is_whitespace() || matches!(c, '/' | '"' | '\''))
        });
    let tag = Tag {
        name,
        attributes,
        closing,
        empty,
    };
    Some((tag, end + 2))
}

/// Parse the `<b>`, `<i>`, `<u>`, `<a>` and `<span foreground|weight|size>`
/// subset.
///
/// Any other tag ([`read_tag`]) and any other attribute is dropped and logged
/// once; a comment (`<!-- … -->`) is dropped; what is no tag or no entity is
/// text. This never panics and never returns a span that is not on a char
/// boundary of the returned string:
/// markup reaches here from application models and other processes, which are
/// untrusted input (contract §9, cross-cutting rules).
///
/// The spans are [`MarkupRuns`]'.
#[must_use]
pub fn parse_markup(text: &str) -> (String, Vec<MarkupSpan>) {
    let mut runs = MarkupRuns::default();
    let mut warned = false;
    let mut comments = true;
    let mut rest = text;
    while let Some(ch) = rest.chars().next() {
        if comments && let Some(inside) = rest.strip_prefix("<!--") {
            if let Some(end) = inside.find("-->") {
                rest = &inside[end + 3..];
                continue;
            }
            // Nor does any after it end, so there is no need to look again.
            comments = false;
        }
        if let Some((tag, len)) = read_tag(rest) {
            let name = tag.name.to_ascii_lowercase();
            warned |= !(tag.empty
                || if tag.closing {
                    runs.close(&name)
                } else {
                    runs.open(&name, tag.attributes)
                });
            rest = &rest[len..];
            continue;
        }
        let decoded = decode_entity(rest);
        warned |= ch == '&' && decoded.is_none();
        let (shown, len) = decoded.unwrap_or((ch, ch.len_utf8()));
        runs.push(shown);
        rest = &rest[len..];
    }
    if warned {
        MARKUP_WARNED.call_once(|| {
            tracing::warn!(
                "markup outside the <b>/<i>/<u>/<a>/<span foreground|weight|size> subset was dropped"
            );
        });
    }
    runs.finish()
}

/// What an attribute's value, or any text, says once its entities are read.
fn decode_entities(mut value: &str) -> String {
    let mut decoded = String::with_capacity(value.len());
    while let Some(first) = value.chars().next() {
        let (shown, len) = decode_entity(value).unwrap_or((first, first.len_utf8()));
        decoded.push(shown);
        value = &value[len..];
    }
    decoded
}

/// The `name=value` pairs of a tag, up to one whose quote never ends. A
/// value may have no quotes: it then ends at the next space. It is as
/// written, entities and all.
pub fn markup_attributes(attributes: &str) -> impl Iterator<Item = (&str, &str)> {
    let mut rest = attributes;
    std::iter::from_fn(move || {
        let (before, after) = rest.split_once('=')?;
        // What has no value (`<img hidden alt="…">`) is not part of the name.
        let name = before.split_whitespace().next_back().unwrap_or("");
        let after = after.trim_start();
        let (value, more) = match after.chars().next() {
            Some(quote @ ('"' | '\'')) => after[1..].split_once(quote)?,
            _ => after.split_once(char::is_whitespace).unwrap_or((after, "")),
        };
        rest = more;
        Some((name, value))
    })
}

/// Read `foreground`, `weight` and `size` off a `<span …>` attribute list.
/// An attribute that does not parse is dropped, never defaulted to nonsense.
fn apply_span_attrs(attrs: &str, look: &mut MarkupSpan) {
    for (name, value) in markup_attributes(attrs) {
        let value = decode_entities(value);
        let value = value.as_str();
        match name.to_ascii_lowercase().as_str() {
            "foreground" | "color" => {
                if let Some(rgba) = parse_markup_color(value) {
                    look.color = Some(rgba);
                }
            }
            "weight" => {
                if let Ok(w) = value.parse::<f32>() {
                    if w.is_finite() && (1.0..=1000.0).contains(&w) {
                        look.weight = Some(w);
                    }
                } else {
                    look.weight = match value.to_ascii_lowercase().as_str() {
                        "bold" => Some(BOLD),
                        "normal" => Some(400.0),
                        _ => look.weight,
                    };
                }
            }
            "size" => {
                if let Ok(size) = value.parse::<f32>()
                    && size.is_finite()
                    && size > 0.0
                {
                    look.size_px = Some(size);
                }
            }
            _ => {}
        }
    }
}

/// `#rgb`, `#rrggbb` and the sixteen HTML colour names Pango markup uses.
fn parse_markup_color(value: &str) -> Option<Rgba> {
    let value = value.trim();
    if let Some(hex) = value.strip_prefix('#') {
        // Digits only: the slices below are by byte, and the number parser
        // takes a sign.
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let expand = |c: u8| -> f32 { f32::from(c) / 255.0 };
        let byte = |s: &str| u8::from_str_radix(s, 16).ok();
        return match hex.len() {
            3 => {
                let mut it = hex.chars();
                let mut nibble = || {
                    let c = it.next()?;
                    let v = c.to_digit(16)? as u8;
                    Some(expand(v * 17))
                };
                Some(Rgba {
                    r: nibble()?,
                    g: nibble()?,
                    b: nibble()?,
                    a: 1.0,
                })
            }
            6 => Some(Rgba {
                r: expand(byte(&hex[0..2])?),
                g: expand(byte(&hex[2..4])?),
                b: expand(byte(&hex[4..6])?),
                a: 1.0,
            }),
            _ => None,
        };
    }
    let named = |r: f32, g: f32, b: f32| Some(Rgba { r, g, b, a: 1.0 });
    match value.to_ascii_lowercase().as_str() {
        "black" => named(0.0, 0.0, 0.0),
        "white" => named(1.0, 1.0, 1.0),
        "red" => named(1.0, 0.0, 0.0),
        "green" => named(0.0, 0.5019608, 0.0),
        "blue" => named(0.0, 0.0, 1.0),
        "yellow" => named(1.0, 1.0, 0.0),
        "cyan" | "aqua" => named(0.0, 1.0, 1.0),
        "magenta" | "fuchsia" => named(1.0, 0.0, 1.0),
        "gray" | "grey" => named(0.5019608, 0.5019608, 0.5019608),
        "silver" => named(0.7529412, 0.7529412, 0.7529412),
        "maroon" => named(0.5019608, 0.0, 0.0),
        "olive" => named(0.5019608, 0.5019608, 0.0),
        "lime" => named(0.0, 1.0, 0.0),
        "teal" => named(0.0, 0.5019608, 0.5019608),
        "navy" => named(0.0, 0.0, 0.5019608),
        "purple" => named(0.5019608, 0.0, 0.5019608),
        _ => None,
    }
}

/// The character that the XML entity `s` starts with stands for, and the
/// entity's length. `None` if it starts with none: an `&` alone is text.
#[must_use]
pub fn decode_entity(s: &str) -> Option<(char, usize)> {
    /// `&#x10FFFF;`, and some zeros to spare.
    const LONGEST: usize = 12;
    let inside = s.strip_prefix('&')?;
    let end = inside.bytes().take(LONGEST - 1).position(|b| b == b';')?;
    let decoded = match &inside[..end] {
        "lt" => '<',
        "gt" => '>',
        "amp" => '&',
        "quot" => '"',
        "apos" => '\'',
        name => {
            let number = name.strip_prefix('#')?;
            let (digits, radix) = match number.strip_prefix(['x', 'X']) {
                Some(hex) => (hex, 16),
                None => (number, 10),
            };
            // `from_str_radix` would take a sign.
            if digits.starts_with('+') {
                return None;
            }
            char::from_u32(u32::from_str_radix(digits, radix).ok()?)?
        }
    };
    Some((decoded, end + 2))
}

#[cfg(test)]
mod tests {
    use super::{
        FontDatabase, FontFace, FontQuery, ShapeKey, ShapedText, TextMetrics, TextStyle,
        css_stretch_to_fc, css_style_to_fc_slant, css_weight_to_fc,
    };
    use crate::css::cascade::CompiledSheet;
    use crate::css::computed::{ComputedStyle, ResolveEnv};
    use crate::css::node::Node;
    use crate::css::registry::Prop;
    use crate::css::select::MatchCx;
    use crate::css::value::{
        FontFamily, FontStyle, GenericFamily, Keyword, Length, LineHeight, Value,
    };
    use std::rc::Rc;

    pub(super) fn style_for(css: &str) -> ComputedStyle {
        let sheet = CompiledSheet::compile(css);
        let node = Node::new("label");
        let mut cx = MatchCx::new();
        ComputedStyle::resolve_chain(&sheet, &node, &ResolveEnv::default(), &mut cx)
    }

    #[test]
    fn the_text_style_reads_every_font_property_off_the_computed_style() {
        let style = style_for(
            "label { font-family: \"Adwaita Sans\", sans-serif; font-size: 20px; \
             font-weight: bold; font-style: italic; font-width: 75%; \
             letter-spacing: 2px; text-transform: uppercase; line-height: 1.5; }",
        );
        let text = TextStyle::from_computed(&style);
        assert_eq!(
            text.families.as_ref(),
            &[
                FontFamily::Named("Adwaita Sans".into()),
                FontFamily::Generic(GenericFamily::SansSerif),
            ]
        );
        assert_eq!(text.size_px, 20.0);
        assert_eq!(text.weight, 700.0);
        assert_eq!(text.style, FontStyle::Italic);
        assert_eq!(text.stretch, 75.0);
        assert_eq!(text.letter_spacing_px, 2.0);
        assert_eq!(text.transform, Keyword::Uppercase);
        assert_eq!(text.line_height, LineHeight::Number(1.5));
    }

    #[test]
    fn an_unstyled_node_gets_the_registrys_initial_font() {
        let text = TextStyle::from_computed(&style_for("other { color: red; }"));
        assert_eq!(
            text.families.as_ref(),
            &[FontFamily::Generic(GenericFamily::SansSerif)]
        );
        assert_eq!(text.weight, 400.0);
        assert_eq!(text.style, FontStyle::Normal);
        assert_eq!(text.stretch, 100.0);
        assert_eq!(text.letter_spacing_px, 0.0);
        assert_eq!(text.transform, Keyword::None);
        assert_eq!(text.line_height, LineHeight::Normal);
        assert!(text.features.is_empty() && text.variations.is_empty());
    }

    #[test]
    fn font_stretch_is_read_only_when_font_width_is_normal() {
        // GTK 4.22 registers both rows; font-width wins where it is set.
        let both = TextStyle::from_computed(&style_for(
            "label { font-width: 125%; font-stretch: condensed; }",
        ));
        assert_eq!(both.stretch, 125.0, "font-width must win over font-stretch");

        let stretch_only =
            TextStyle::from_computed(&style_for("label { font-stretch: condensed; }"));
        assert_eq!(stretch_only.stretch, 75.0, "the condensed keyword is 75%");
    }

    #[test]
    fn the_text_style_hands_the_database_a_query_and_a_key() {
        let style = style_for("label { font-size: 18px; text-transform: lowercase; }");
        let text = TextStyle::from_computed(&style);
        let mut db = FontDatabase::probe_only();
        let face = db.match_face(&text.query()).expect("system font");
        let run = db.shape(&text.shape_key("ABC", &face));
        assert_eq!(run.size_px, 18.0);
        assert!(!run.blobs.is_empty());

        let untransformed = db.shape(&text.shape_key("abc", &face));
        assert!(
            (run.metrics.width - untransformed.metrics.width).abs() < 0.01,
            "text-transform: lowercase did not reach the shaper through shape_key"
        );
    }

    #[test]
    fn line_height_resolves_against_the_faces_metrics() {
        let metrics = TextMetrics {
            width: 0.0,
            ascent: 12.0,
            descent: 4.0,
            line_height: 18.0,
        };
        let normal = TextStyle::from_computed(&style_for("label { font-size: 20px; }"));
        assert_eq!(
            normal.line_height_px(&metrics),
            18.0,
            "`normal` is the face's own"
        );

        let numeric =
            TextStyle::from_computed(&style_for("label { font-size: 20px; line-height: 1.5; }"));
        assert_eq!(numeric.line_height_px(&metrics), 30.0);

        let absolute =
            TextStyle::from_computed(&style_for("label { font-size: 20px; line-height: 26px; }"));
        assert_eq!(absolute.line_height_px(&metrics), 26.0);

        // F78/H4: a percentage resolves against the element's own font-size,
        // and it is resolved by the *computed* pass -- which is where the
        // contract's resolution order puts it -- so what reaches the text
        // stack is already an absolute length.
        // Mutation check: drop the `line-height` percentage arm in
        // `computed.rs`'s `resolve_value` and the assertion on the computed
        // value below fails.
        let computed = style_for("label { font-size: 20px; line-height: 150%; }");
        assert_eq!(
            computed.raw(Prop::LineHeight),
            &Value::LineHeight(LineHeight::Length(Length::px(30.0))),
            "a percentage line-height is absolute by computed time"
        );
        let percent = TextStyle::from_computed(&computed);
        assert_eq!(percent.line_height_px(&metrics), 30.0);

        // And the belt-and-braces arm still holds for a hand-built style
        // that was never near the cascade.
        // Mutation check: drop the `Length::Percent` arm in
        // `line_height_px` and this reads the face's 18.
        let by_hand = TextStyle {
            line_height: LineHeight::Length(Length::Percent(1.5)),
            ..percent
        };
        assert_eq!(by_hand.line_height_px(&metrics), 30.0);
    }

    /// F77/H1: an explicit `font-width` wins over `font-stretch` even when
    /// it computes to the same 100% an unset one does.
    ///
    /// Mutation check: compare `stretch_percent(FontWidth)` against 100.0
    /// instead of asking `is_specified` and the first case below reads 200.
    #[test]
    fn an_explicit_font_width_beats_font_stretch() {
        // Both set: the L4 name wins, even at its initial value.
        let both = TextStyle::from_computed(&style_for(
            "label { font-stretch: ultra-expanded; font-width: normal }",
        ));
        assert!(
            (both.stretch - 100.0).abs() < 1e-3,
            "an explicit font-width: normal lost: {}",
            both.stretch
        );
        // Only `font-stretch` set: it is what there is.
        let legacy = TextStyle::from_computed(&style_for("label { font-stretch: ultra-expanded }"));
        assert!(
            (legacy.stretch - 200.0).abs() < 1e-3,
            "font-stretch alone was ignored: {}",
            legacy.stretch
        );
        // Only `font-width` set.
        let modern = TextStyle::from_computed(&style_for("label { font-width: 62.5% }"));
        assert!(
            (modern.stretch - 62.5).abs() < 1e-3,
            "font-width alone was ignored: {}",
            modern.stretch
        );
        // Neither: the initial.
        let neither = TextStyle::from_computed(&style_for("label { color: #000 }"));
        assert!(
            (neither.stretch - 100.0).abs() < 1e-3,
            "{}",
            neither.stretch
        );
    }

    #[test]
    fn a_relative_font_weight_is_not_collapsed_to_normal() {
        // F76/H3. `bolder`/`lighter` failed the `Absolute` guard and fell to
        // 400, so `bolder` produced a *lighter* face than a bold parent got.
        // `ComputedStyle::resolve` now makes them absolute against the
        // parent's weight (CSS Fonts 4 §2.2), which for this parentless
        // label is the initial 400.
        // Mutation check: drop the relative-weight step in `resolve` and
        // both of these fall back to 400.
        let bolder = TextStyle::from_computed(&style_for("label { font-weight: bolder }"));
        assert!(bolder.weight > 400.0, "bolder is bolder: {}", bolder.weight);
        let lighter = TextStyle::from_computed(&style_for("label { font-weight: lighter }"));
        assert!(
            lighter.weight < 400.0,
            "lighter is lighter: {}",
            lighter.weight
        );
    }

    fn db() -> FontDatabase {
        FontDatabase::probe_only()
    }

    fn sans() -> Vec<FontFamily> {
        vec![FontFamily::Generic(GenericFamily::SansSerif)]
    }

    fn query(families: &[FontFamily]) -> FontQuery<'_> {
        FontQuery {
            families,
            weight: 400.0,
            style: FontStyle::Normal,
            stretch: 100.0,
        }
    }

    #[test]
    fn a_sans_serif_query_resolves_to_something() {
        // Deliberately NOT a fixed family: CI may have any UI face installed
        // (spec §6). Mutation check: returning None unconditionally fails.
        let mut db = db();
        let families = sans();
        let face = db
            .match_face(&FontQuery {
                families: &families,
                weight: 400.0,
                style: FontStyle::Normal,
                stretch: 100.0,
            })
            .expect("no system font found; install dejavu/liberation/noto sans");
        assert!(face.path.exists(), "the matched face must be a real file");
        assert!(!face.family.is_empty());
    }

    #[test]
    fn the_css_and_fontconfig_scales_are_a_table_lookup_not_a_cast() {
        // research/taffy-fontconfig.md §2.4: the two scales are NOT
        // proportional. Mutation check: `w as i32 / 4` passes none of these.
        assert_eq!(css_weight_to_fc(100.0), 0);
        assert_eq!(css_weight_to_fc(400.0), 80);
        assert_eq!(css_weight_to_fc(600.0), 180);
        assert_eq!(css_weight_to_fc(700.0), 200);
        assert_eq!(css_weight_to_fc(900.0), 210);
        assert_eq!(
            css_weight_to_fc(450.0),
            90,
            "interpolated between 400 and 500"
        );

        assert_eq!(css_stretch_to_fc(50.0), 50);
        assert_eq!(css_stretch_to_fc(100.0), 100);
        assert_eq!(css_stretch_to_fc(200.0), 200);
        assert_eq!(css_stretch_to_fc(75.0), 75);

        assert_eq!(css_style_to_fc_slant(FontStyle::Normal), 0);
        assert_eq!(css_style_to_fc_slant(FontStyle::Italic), 100);
        assert_eq!(css_style_to_fc_slant(FontStyle::Oblique(14.0)), 110);
    }

    fn key<'a>(text: &'a str, face: &'a FontFace, size_px: f32) -> ShapeKey<'a> {
        ShapeKey {
            text,
            face,
            size_px,
            letter_spacing_px: 0.0,
            features: &[],
            variations: &[],
            transform: Keyword::None,
        }
    }

    fn shaped(db: &mut FontDatabase, text: &str, size_px: f32) -> Rc<ShapedText> {
        let families = sans();
        let face = db.match_face(&query(&families)).expect("system font");
        db.shape(&key(text, &face, size_px))
    }

    #[test]
    fn measurement_scales_with_size_and_length() {
        let mut db = db();
        let small = shaped(&mut db, "Click me", 14.0);
        let large = shaped(&mut db, "Click me", 28.0);
        assert!(
            small.metrics.width > 0.0,
            "zero-width measurement means no hmtx data reached us"
        );
        assert!(
            large.metrics.width > small.metrics.width * 1.8,
            "28px measured {} vs 14px {}: advances are not scaling with size",
            large.metrics.width,
            small.metrics.width
        );
        let longer = shaped(&mut db, "Click me twice", 14.0);
        assert!(longer.metrics.width > small.metrics.width);

        assert!(small.metrics.ascent > 0.0 && small.metrics.descent > 0.0);
        assert!(small.metrics.line_height >= small.metrics.ascent + small.metrics.descent);
    }

    #[test]
    fn shaping_produces_one_positioned_glyph_per_character() {
        let mut db = db();
        let run = shaped(&mut db, "Click me", 14.0);
        let blob = run.blobs.first().expect("shaping produced no runs");
        let glyphs: usize = blob.runs().iter().map(|r| r.glyphs.len()).sum();
        assert_eq!(
            glyphs,
            "Click me".chars().count(),
            "Latin text with no ligatures should shape 1:1"
        );
        for run in blob.runs() {
            assert_eq!(run.glyphs.len(), run.positions.len());
        }
        let first = &blob.runs()[0];
        for pair in first.positions.windows(2) {
            assert!(pair[1].x > pair[0].x, "glyph positions did not advance");
        }
    }

    #[test]
    fn shaping_returns_the_blob_the_metrics_and_the_face_together() {
        let mut db = db();
        let families = sans();
        let face = db.match_face(&query(&families)).expect("system font");
        let run = db.shape(&key("Click me", &face, 14.0));
        assert!(!run.blobs.is_empty());
        assert_eq!(run.face, face);
        assert_eq!(run.size_px, 14.0);

        let empty = db.shape(&key("", &face, 14.0));
        assert!(empty.blobs.is_empty(), "empty text must not build a blob");
        assert_eq!(empty.metrics.width, 0.0);
        assert!(
            empty.metrics.line_height > 0.0,
            "an empty label still occupies a line"
        );
    }

    #[test]
    fn the_last_glyph_origin_sits_inside_the_measured_width() {
        let mut db = db();
        let run = shaped(&mut db, "Click me", 14.0);
        let blob = run.blobs.first().expect("blob");
        let last = blob.runs()[0].positions.last().copied().expect("positions");
        assert!(
            last.x < run.metrics.width && last.x > run.metrics.width * 0.5,
            "last glyph origin {} is not inside the measured width {}",
            last.x,
            run.metrics.width
        );
    }

    #[test]
    fn letter_spacing_widens_the_run_by_one_step_per_glyph() {
        let mut db = db();
        let families = sans();
        let face = db.match_face(&query(&families)).expect("system font");
        let tight = db.shape(&key("Click me", &face, 14.0));
        let mut spaced_key = key("Click me", &face, 14.0);
        spaced_key.letter_spacing_px = 3.0;
        let spaced = db.shape(&spaced_key);

        let glyphs = "Click me".chars().count() as f32;
        assert!(
            (spaced.metrics.width - (tight.metrics.width + 3.0 * glyphs)).abs() < 0.01,
            "letter-spacing 3px over {glyphs} glyphs widened {} to {}",
            tight.metrics.width,
            spaced.metrics.width
        );

        let tight_positions = &tight.blobs.first().expect("blob").runs()[0].positions;
        let spaced_positions = &spaced.blobs.first().expect("blob").runs()[0].positions;
        // The nth glyph has n spacing steps in front of it; the first has none.
        assert!((spaced_positions[0].x - tight_positions[0].x).abs() < 0.01);
        assert!((spaced_positions[3].x - (tight_positions[3].x + 9.0)).abs() < 0.01);
    }

    #[test]
    fn a_transform_changes_the_glyphs_and_the_cache_key() {
        let mut db = db();
        let families = sans();
        let face = db.match_face(&query(&families)).expect("system font");
        let plain = db.shape(&key("click", &face, 14.0));
        let mut upper_key = key("click", &face, 14.0);
        upper_key.transform = Keyword::Uppercase;
        let upper = db.shape(&upper_key);
        assert!(
            upper.metrics.width > plain.metrics.width,
            "CLICK ({}) is not wider than click ({}) — was the transform applied?",
            upper.metrics.width,
            plain.metrics.width
        );
        assert_eq!(
            db.shape_cache_len(),
            2,
            "the transform is not part of the cache key"
        );
    }

    #[test]
    fn the_shape_cache_stops_growing_at_its_capacity() {
        // The caches are keyed by things a stylesheet controls, so an
        // unbounded map is unbounded by the theme. Inserting one more than
        // the cap must evict the oldest entry, not grow.
        let mut db = db();
        let families = sans();
        let face = db.match_face(&query(&families)).expect("system font");

        let first = db.shape(&key("label 0", &face, 14.0));
        for i in 1..super::SHAPE_CACHE_CAPACITY {
            let text = format!("label {i}");
            let _ = db.shape(&key(&text, &face, 14.0));
        }
        assert_eq!(db.shape_cache_len(), super::SHAPE_CACHE_CAPACITY);
        assert!(
            Rc::ptr_eq(&first, &db.shape(&key("label 0", &face, 14.0))),
            "a full-but-not-over cache must still be serving its oldest entry"
        );

        // One past the cap: the oldest goes, the cache does not grow.
        let text = format!("label {}", super::SHAPE_CACHE_CAPACITY);
        let _ = db.shape(&key(&text, &face, 14.0));
        assert_eq!(
            db.shape_cache_len(),
            super::SHAPE_CACHE_CAPACITY,
            "the shape cache grew past its capacity"
        );
        assert!(
            !Rc::ptr_eq(&first, &db.shape(&key("label 0", &face, 14.0))),
            "the oldest entry was not the one evicted"
        );

        // And it stays capped however far past it goes.
        for i in 0..(super::SHAPE_CACHE_CAPACITY * 3) {
            let text = format!("more {i}");
            let _ = db.shape(&key(&text, &face, 14.0));
            assert!(db.shape_cache_len() <= super::SHAPE_CACHE_CAPACITY);
        }
    }

    #[test]
    fn the_face_cache_stops_growing_at_its_capacity() {
        let mut db = db();
        for i in 0..(super::FACE_CACHE_CAPACITY * 2 + 1) {
            let families = vec![FontFamily::Named(format!("Nonexistent {i}").into())];
            let _ = db.match_face(&query(&families));
            assert!(
                db.match_cache_len() <= super::FACE_CACHE_CAPACITY,
                "the face cache grew past its capacity"
            );
        }
        assert_eq!(db.match_cache_len(), super::FACE_CACHE_CAPACITY);
    }

    #[test]
    fn a_bounded_cache_keeps_the_newest_entries_and_replaces_in_place() {
        let mut cache: super::BoundedCache<u32, &str> = super::BoundedCache::new(3);
        for (k, v) in [(1, "a"), (2, "b"), (3, "c")] {
            cache.insert(k, v);
        }
        assert_eq!(cache.len(), 3);
        // Replacing an existing key must not queue a second eviction slot.
        cache.insert(2, "B");
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.get(&2), Some(&"B"));
        assert_eq!(cache.get(&1), Some(&"a"), "the replace evicted something");

        cache.insert(4, "d");
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.get(&1), None, "the oldest key survived eviction");
        assert_eq!(cache.get(&2), Some(&"B"), "a replaced key kept its slot");
        assert_eq!(cache.get(&4), Some(&"d"));

        cache.clear();
        assert_eq!(cache.len(), 0);
        cache.insert(5, "e");
        assert_eq!(cache.len(), 1, "clear left stale eviction bookkeeping");

        // A zero capacity would divide the cache by zero conceptually; it is
        // clamped to one rather than made useless or unbounded.
        let mut tiny: super::BoundedCache<u32, u32> = super::BoundedCache::new(0);
        tiny.insert(1, 1);
        tiny.insert(2, 2);
        assert_eq!(tiny.len(), 1);
    }

    /// Both that it has, of each: a password is wiped there.
    // Mutation checks: drop the key of an entry that is evicted, of one that is replaced, or of one
    // that is forgotten.
    #[test]
    fn a_bounded_cache_disposes_of_each_key_that_it_does_not_need() {
        thread_local!(static GONE: std::cell::RefCell<Vec<u32>> = const {
            std::cell::RefCell::new(Vec::new())
        });
        let mut cache = super::BoundedCache::disposing(2, |key| {
            GONE.with_borrow_mut(|gone| gone.push(key));
        });
        let mut gone_after = |key| {
            match key {
                0 => cache.forget(|key| *key == 2),
                9 => cache.clear(),
                _ => cache.insert(key, ()),
            }
            GONE.take()
        };
        assert!(gone_after(1).is_empty());
        assert_eq!(gone_after(1), [1]);
        assert!(gone_after(2).is_empty());
        assert_eq!(gone_after(3), [1, 1]);
        assert_eq!(gone_after(0), [2, 2]);
        assert_eq!(gone_after(9), [3, 3]);
    }

    #[test]
    fn identical_keys_are_served_from_the_shaping_cache() {
        let mut db = db();
        let families = sans();
        let face = db.match_face(&query(&families)).expect("system font");
        let first = db.shape(&key("Click me", &face, 14.0));
        let second = db.shape(&key("Click me", &face, 14.0));
        assert!(Rc::ptr_eq(&first, &second), "the same key reshaped");
        assert_eq!(db.shape_cache_len(), 1);

        db.clear_caches();
        let third = db.shape(&key("Click me", &face, 14.0));
        assert!(
            !Rc::ptr_eq(&first, &third),
            "clear_caches did not drop the shaping cache"
        );
    }

    #[test]
    fn shaping_never_panics_on_hostile_text() {
        let mut db = db();
        let families = sans();
        let face = db.match_face(&query(&families)).expect("system font");
        for text in [
            "",
            " ",
            "\u{0}",
            "\u{200b}\u{feff}",
            "مرحبا بالعالم",
            "🇯🇵👩‍👩‍👧‍👦",
            "e\u{301}\u{301}",
            "\u{10FFFF}",
        ] {
            for size in [0.0_f32, -12.0, 1.0, 4096.0, f32::NAN] {
                let mut hostile = key(text, &face, size);
                hostile.letter_spacing_px = if size.is_nan() { f32::INFINITY } else { -100.0 };
                let _ = db.shape(&hostile);
            }
        }
        let long = "Click me ".repeat(2_000);
        let _ = db.shape(&key(&long, &face, 14.0));
    }

    #[test]
    fn a_probe_only_database_reports_no_fontconfig() {
        assert!(!FontDatabase::probe_only().has_fontconfig());
    }

    #[test]
    fn the_probe_only_database_resolves_a_face_without_fontconfig() {
        // Mutation check: making `has_fontconfig` return `true` unconditionally
        // passes the first assertion regardless of `probe_only`'s body.
        let mut db = db();
        assert!(
            !db.has_fontconfig(),
            "probe_only must not initialise fontconfig"
        );
        let families = sans();
        let face = db
            .match_face(&FontQuery {
                families: &families,
                weight: 400.0,
                style: FontStyle::Normal,
                stretch: 100.0,
            })
            .expect(
                "no font found among FONT_CANDIDATES; install adwaita-fonts/dejavu/liberation/noto",
            );
        assert!(
            face.path.is_file(),
            "{} is not a readable file",
            face.path.display()
        );
        assert!(
            !face.family.is_empty(),
            "the probed face reported no family name"
        );
        assert_eq!(face.index, 0, "the probe list only ever loads face 0");
    }

    #[test]
    fn a_typeface_is_loaded_once_per_face_and_cached() {
        // Mutation check: skipping the cache insert in `typeface` fails the
        // `Arc::ptr_eq` assertion because a fresh allocation is loaded each call.
        let mut db = db();
        let families = sans();
        let face = db
            .match_face(&FontQuery {
                families: &families,
                weight: 400.0,
                style: FontStyle::Normal,
                stretch: 100.0,
            })
            .expect("system font");
        let first = db.typeface(&face).expect("typeface");
        let second = db.typeface(&face).expect("typeface");
        assert!(
            std::sync::Arc::ptr_eq(&first, &second),
            "the typeface cache handed out two different allocations for one face"
        );
        assert_eq!(first.family_name(), face.family);
        let instance = FontFace {
            index: 3 << 16,
            ..face.clone()
        };
        let third = db.typeface(&instance).expect("typeface");
        assert!(
            std::sync::Arc::ptr_eq(&first, &third),
            "an instance of a variable font was read for itself"
        );

        db.clear_caches();
        let third = db.typeface(&face).expect("typeface");
        assert!(
            !std::sync::Arc::ptr_eq(&first, &third),
            "clear_caches did not drop the typeface cache"
        );
    }

    /// A collection of the font there is and the same with half the units to an
    /// em, which makes it twice as wide.
    ///
    /// Mutation check: load face 0 whatever the index; or take the index with
    /// the instance of a variable font in its upper half.
    #[test]
    fn a_face_of_a_collection_is_the_one_asked_for() {
        let mut db = db();
        let families = sans();
        let query = FontQuery {
            families: &families,
            weight: 400.0,
            style: FontStyle::Normal,
            stretch: 100.0,
        };
        let single = db.match_face(&query).expect("system font");
        let font = std::fs::read(&single.path).expect("the font");
        assert_ne!(&font[..4], b"ttcf", "this font is one already");
        let u16_at = |data: &[u8], at: usize| u16::from_be_bytes([data[at], data[at + 1]]);
        let u32_at = |data: &[u8], at: usize| {
            u32::from_be_bytes(data[at..at + 4].try_into().expect("four bytes"))
        };
        let mut file = b"ttcf\0\x01\0\0\0\0\0\x02".to_vec();
        let starts = [20, (20 + font.len()).next_multiple_of(4)];
        for start in starts {
            file.extend((start as u32).to_be_bytes());
        }
        for (nth, start) in starts.into_iter().enumerate() {
            file.resize(start, 0);
            file.extend(&font);
            for table in 0..usize::from(u16_at(&font, 4)) {
                let record = 12 + table * 16;
                let offset = u32_at(&font, record + 8) as usize;
                let moved = (start + offset) as u32;
                file[start + record + 8..][..4].copy_from_slice(&moved.to_be_bytes());
                if nth == 1 && &font[record..record + 4] == b"head" {
                    let half = u16_at(&font, offset + 18) / 2;
                    file[start + offset + 18..][..2].copy_from_slice(&half.to_be_bytes());
                }
            }
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("two.ttc");
        std::fs::write(&path, file).expect("write the collection");
        let mut width = |index: i32| {
            let face = FontFace {
                path: path.clone(),
                index,
                family: String::new(),
            };
            let font = db.font(&face, 20.0).expect("a face of the collection");
            font.measure_text("Hill")
        };
        let (first, second) = (width(0), width(1));
        assert!(
            first > 0.0 && (second / first - 2.0).abs() < 0.01,
            "{first} {second}"
        );
        assert_eq!(width(1 | 3 << 16), second, "an instance of the second");
    }

    #[test]
    fn a_font_carries_the_requested_size_and_an_x_height_ratio() {
        // Mutation check: returning `x_height / PROBE_SIZE` unconditionally in
        // `ex_ratio` (dropping the finite/positive guard) still passes this
        // test on a real face, but fails
        // `an_unreadable_face_resolves_to_nothing_rather_than_panicking` below.
        let mut db = db();
        let families = sans();
        let face = db
            .match_face(&FontQuery {
                families: &families,
                weight: 400.0,
                style: FontStyle::Normal,
                stretch: 100.0,
            })
            .expect("system font");
        let font = db.font(&face, 28.0).expect("font");
        let metrics = font.metrics();
        assert!(
            metrics.line_height() > 14.0,
            "28px face reported a {}px line height",
            metrics.line_height()
        );
        let ratio = db.ex_ratio(&face);
        assert!(
            (0.2..=0.9).contains(&ratio),
            "x-height/em ratio {ratio} is outside every real UI face's range"
        );
    }

    #[test]
    fn an_unreadable_face_resolves_to_nothing_rather_than_panicking() {
        // Mutation check: making `ex_ratio` unconditionally compute
        // `x_height / PROBE_SIZE` panics here on the `None` font instead of
        // returning the documented 0.5 fallback.
        let mut db = db();
        let missing = FontFace {
            path: std::path::PathBuf::from("/nonexistent/font/does-not-exist.ttf"),
            index: 0,
            family: String::from("Nothing"),
        };
        assert!(db.typeface(&missing).is_none());
        assert!(db.font(&missing, 14.0).is_none());
        assert_eq!(
            db.ex_ratio(&missing),
            0.5,
            "the documented ex-ratio fallback"
        );
    }

    #[test]
    fn css_weights_map_onto_fontconfigs_own_scale() {
        // fontconfig's FcWeightFromOpenType table, the mapping `fc-match` itself
        // uses. Verified on this machine: `fc-match "DejaVu Sans:weight=200"`
        // resolves to DejaVu Sans Bold, `weight=80` to Book.
        assert_eq!(css_weight_to_fc(100.0), 0, "thin");
        assert_eq!(css_weight_to_fc(200.0), 40, "extra-light");
        assert_eq!(css_weight_to_fc(300.0), 50, "light");
        assert_eq!(css_weight_to_fc(350.0), 55, "semi-light");
        assert_eq!(css_weight_to_fc(380.0), 75, "book");
        assert_eq!(css_weight_to_fc(400.0), 80, "regular");
        assert_eq!(css_weight_to_fc(500.0), 100, "medium");
        assert_eq!(css_weight_to_fc(600.0), 180, "semi-bold");
        assert_eq!(css_weight_to_fc(700.0), 200, "bold");
        assert_eq!(css_weight_to_fc(800.0), 205, "extra-bold");
        assert_eq!(css_weight_to_fc(900.0), 210, "black");
        assert_eq!(css_weight_to_fc(1000.0), 215, "extra-black");
    }

    #[test]
    fn css_weights_between_table_rows_interpolate_and_clamp() {
        // 450 is halfway between 400 (fc 80) and 500 (fc 100).
        assert_eq!(css_weight_to_fc(450.0), 90);
        // 650 is halfway between 600 (fc 180) and 700 (fc 200).
        assert_eq!(css_weight_to_fc(650.0), 190);
        // Outside the table the ends hold, they do not extrapolate.
        assert_eq!(css_weight_to_fc(0.0), 0);
        assert_eq!(css_weight_to_fc(-500.0), 0);
        assert_eq!(css_weight_to_fc(5000.0), 215);
    }

    #[test]
    fn css_stretch_percentages_map_onto_fc_width() {
        assert_eq!(css_stretch_to_fc(50.0), 50, "ultra-condensed");
        assert_eq!(css_stretch_to_fc(62.5), 63, "extra-condensed");
        assert_eq!(css_stretch_to_fc(75.0), 75, "condensed");
        assert_eq!(css_stretch_to_fc(87.5), 87, "semi-condensed");
        assert_eq!(css_stretch_to_fc(100.0), 100, "normal");
        assert_eq!(css_stretch_to_fc(112.5), 113, "semi-expanded");
        assert_eq!(css_stretch_to_fc(125.0), 125, "expanded");
        assert_eq!(css_stretch_to_fc(150.0), 150, "extra-expanded");
        assert_eq!(css_stretch_to_fc(200.0), 200, "ultra-expanded");
        // The two scales are not proportional: 68.75% sits between
        // extra-condensed (63) and condensed (75), i.e. 69, not 68.
        assert_eq!(css_stretch_to_fc(68.75), 69);
        assert_eq!(
            css_stretch_to_fc(10.0),
            50,
            "clamped at the ultra-condensed end"
        );
        assert_eq!(
            css_stretch_to_fc(900.0),
            200,
            "clamped at the ultra-expanded end"
        );
    }

    #[test]
    fn css_styles_map_onto_fc_slant() {
        assert_eq!(css_style_to_fc_slant(FontStyle::Normal), 0);
        assert_eq!(css_style_to_fc_slant(FontStyle::Italic), 100);
        assert_eq!(css_style_to_fc_slant(FontStyle::Oblique(14.0)), 110);
        assert_eq!(css_style_to_fc_slant(FontStyle::Oblique(-14.0)), 110);
        // `oblique 0deg` is upright, per CSS Fonts 4.
        assert_eq!(css_style_to_fc_slant(FontStyle::Oblique(0.0)), 0);
    }

    #[test]
    fn the_scale_conversions_never_panic_on_hostile_numbers() {
        for value in [
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::MAX,
            f32::MIN,
            f32::MIN_POSITIVE,
            -0.0,
            0.0,
            1e30,
            -1e30,
        ] {
            let _ = css_weight_to_fc(value);
            let _ = css_stretch_to_fc(value);
            let _ = css_style_to_fc_slant(FontStyle::Oblique(value));
        }
        // A non-finite input must land on the neutral row, never on 0 or a
        // saturated cast.
        assert_eq!(css_weight_to_fc(f32::NAN), 80);
        assert_eq!(css_stretch_to_fc(f32::NAN), 100);
        assert_eq!(css_style_to_fc_slant(FontStyle::Oblique(f32::NAN)), 110);
    }

    use std::process::Command;

    /// `fc-match`'s answer for a pattern, or `None` when fc-match is absent.
    fn fc_match_file(pattern: &str) -> Option<String> {
        let output = Command::new("fc-match")
            .arg("--format=%{file}")
            .arg(pattern)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let file = String::from_utf8(output.stdout).ok()?;
        (!file.trim().is_empty()).then(|| file.trim().to_string())
    }

    #[test]
    fn a_generic_family_resolves_to_something() {
        let mut db = FontDatabase::new();
        let families = sans();
        let face = db
            .match_face(&query(&families))
            .expect("sans-serif resolved to no face at all");
        // Deliberately NOT a fixed family: which face `sans-serif` means is the
        // machine's business (spec section 6).
        assert!(
            face.path.is_file(),
            "{} is not readable",
            face.path.display()
        );
        assert!(!face.family.is_empty());
    }

    /// Mutation checks: ask fontconfig each time; do not keep what it answers, or keep it when
    /// the caches are cleared.
    #[cfg(feature = "fontconfig")]
    #[test]
    fn fontconfig_is_asked_once_by_all_databases() {
        let families = [FontFamily::Named("Asked for once".into())];
        let query = query(&families);
        let key = super::match_cache_key(&query);
        let mut db = FontDatabase::new();
        if !db.has_fontconfig() {
            eprintln!("fontconfig unavailable; check skipped");
            return;
        }
        let mut other_db = FontDatabase::new();
        assert!(std::sync::Arc::ptr_eq(&db.matched, &other_db.matched));
        // Other tests clear that one.
        let own = std::sync::Arc::new(std::sync::Mutex::new(super::BoundedCache::new(4)));
        db.matched = std::sync::Arc::clone(&own);
        other_db.matched = std::sync::Arc::clone(&own);
        let answer = db.match_face(&query);
        let mut matched = own.lock().expect("no panic");
        assert_eq!(matched.get(&key), Some(&answer));
        let other = Some(FontFace {
            path: "/other".into(),
            index: 0,
            family: "Other".into(),
        });
        matched.insert(key, other.clone());
        drop(matched);
        assert_eq!(other_db.match_face(&query), other);
        db.clear_caches();
        assert_eq!(db.match_face(&query), answer);
    }

    #[test]
    fn the_query_matches_what_fc_match_would_pick() {
        let mut db = FontDatabase::new();
        if !db.has_fontconfig() {
            eprintln!("fontconfig unavailable; parity check skipped");
            return;
        }
        let Some(expected) = fc_match_file("sans-serif:weight=200:slant=0:width=100") else {
            eprintln!("fc-match unavailable; parity check skipped");
            return;
        };
        let families = [FontFamily::Generic(GenericFamily::SansSerif)];
        let bold = FontQuery {
            families: &families,
            weight: 700.0,
            style: FontStyle::Normal,
            stretch: 100.0,
        };
        let face = db.match_face(&bold).expect("bold sans-serif");
        assert_eq!(
            face.path.to_string_lossy(),
            expected,
            "our FcPattern disagrees with fc-match for bold sans-serif"
        );
    }

    #[test]
    fn a_named_family_is_offered_before_the_generic_fallback() {
        let mut db = FontDatabase::new();
        if !db.has_fontconfig() {
            eprintln!("fontconfig unavailable; family-order check skipped");
            return;
        }
        let Some(expected) = fc_match_file("monospace") else {
            eprintln!("fc-match unavailable; family-order check skipped");
            return;
        };
        let families = [
            FontFamily::Named("Definitely Not An Installed Family".into()),
            FontFamily::Generic(GenericFamily::Monospace),
        ];
        let face = db.match_face(&query(&families)).expect("monospace");
        assert_eq!(
            face.path.to_string_lossy(),
            expected,
            "an unknown first family must fall through to the next one, not abort the match"
        );
    }

    #[test]
    fn matches_are_cached_per_query() {
        let mut db = FontDatabase::new();
        let families = sans();
        let first = db.match_face(&query(&families));
        let second = db.match_face(&query(&families));
        assert_eq!(first, second, "two identical queries disagreed");

        let mut heavier = query(&families);
        heavier.weight = 900.0;
        // A different query must not be served from the first one's slot; it
        // may legitimately resolve to the same file on a one-weight system, so
        // assert on the cache size, not on the face.
        let _ = db.match_face(&heavier);
        assert_eq!(
            db.match_cache_len(),
            2,
            "the weight is not part of the cache key"
        );
    }

    /// What a body asks of fontconfig is bounded by the weights and slopes
    /// there are, however many of its runs differ.
    ///
    /// Mutation check: put the size back in the query, or take a span's
    /// weight as it is.
    #[test]
    fn the_looks_of_a_body_are_few_font_matches() {
        let mut db = FontDatabase::new();
        let markup: String = (0..64)
            .map(|i| format!("<span size='{}.5' weight='{}'>a</span>b", 6 + i, 1 + i * 15))
            .collect();
        let _ = marked(&markup, &mut db, None, super::Ellipsize::None);
        let weights = 10;
        assert!(db.match_cache_len() <= weights, "{}", db.match_cache_len());
    }

    use super::apply_text_transform;

    #[test]
    fn text_transform_none_borrows_the_input_unchanged() {
        let out = apply_text_transform("Click me", Keyword::None);
        assert_eq!(out, "Click me");
        assert!(
            matches!(out, std::borrow::Cow::Borrowed(_)),
            "`none` must not allocate"
        );
        // Any keyword that is not a text-transform value is also a no-op.
        assert_eq!(apply_text_transform("Click me", Keyword::Solid), "Click me");
    }

    #[test]
    fn text_transform_cases_follow_unicode_not_ascii() {
        assert_eq!(
            apply_text_transform("straße", Keyword::Uppercase),
            "STRASSE"
        );
        assert_eq!(
            apply_text_transform("ÅNGSTRÖM", Keyword::Lowercase),
            "ångström"
        );
        assert_eq!(
            apply_text_transform("ábc déf", Keyword::Capitalize),
            "Ábc Déf"
        );
    }

    #[test]
    fn capitalize_starts_a_word_after_any_whitespace_or_punctuation_run() {
        assert_eq!(
            apply_text_transform("click me now", Keyword::Capitalize),
            "Click Me Now"
        );
        assert_eq!(
            apply_text_transform("  leading", Keyword::Capitalize),
            "  Leading"
        );
        assert_eq!(
            apply_text_transform("multi\tword\nlines", Keyword::Capitalize),
            "Multi\tWord\nLines"
        );
        assert_eq!(
            apply_text_transform("ALREADY UP", Keyword::Capitalize),
            "ALREADY UP",
            "capitalize only touches the first letter of each word"
        );

        // Punctuation is a word boundary, which is what CSS Text and Pango
        // both do -- these two used to come out `Foo-bar` and `(click)`.
        assert_eq!(
            apply_text_transform("foo-bar", Keyword::Capitalize),
            "Foo-Bar"
        );
        assert_eq!(
            apply_text_transform("(click)", Keyword::Capitalize),
            "(Click)"
        );
        assert_eq!(
            apply_text_transform("a.b/c_d", Keyword::Capitalize),
            "A.B/C_D",
            "an underscore is punctuation to CSS, not a letter"
        );

        // F75: an apostrophe *continues* a word but is not itself a letter
        // unit, so one at a word start must not consume the word-start slot.
        // Mutation check: drop the `is_alphanumeric` guard in `capitalize`
        // and these three come out `'tis`, `'click me'` and `\u{2019}Twas`.
        assert_eq!(apply_text_transform("'tis", Keyword::Capitalize), "'Tis");
        assert_eq!(
            apply_text_transform("'click me'", Keyword::Capitalize),
            "'Click Me'"
        );
        assert_eq!(
            apply_text_transform("\u{2019}twas", Keyword::Capitalize),
            "\u{2019}Twas"
        );

        // An apostrophe is not: `don't` is one word.
        assert_eq!(apply_text_transform("don't", Keyword::Capitalize), "Don't");
        assert_eq!(
            apply_text_transform("don\u{2019}t", Keyword::Capitalize),
            "Don\u{2019}t",
            "the typographic apostrophe behaves like the ASCII one"
        );

        // A digit is a typographic letter unit: it takes the word-start slot
        // without changing, and the letter after it is not re-capitalised.
        assert_eq!(
            apply_text_transform("3rd place", Keyword::Capitalize),
            "3rd Place"
        );
    }

    #[test]
    fn full_width_maps_ascii_into_the_fullwidth_block() {
        assert_eq!(apply_text_transform("AB1!", Keyword::FullWidth), "ＡＢ１！");
        assert_eq!(apply_text_transform(" ", Keyword::FullWidth), "\u{3000}");
        assert_eq!(
            apply_text_transform("あ", Keyword::FullWidth),
            "あ",
            "a character that is already full width is left alone"
        );
    }

    #[test]
    fn full_size_kana_promotes_the_small_kana() {
        assert_eq!(
            apply_text_transform("ぁぃっゃ", Keyword::FullSizeKana),
            "あいつや"
        );
        assert_eq!(
            apply_text_transform("ァィッャ", Keyword::FullSizeKana),
            "アイツヤ"
        );
        assert_eq!(
            apply_text_transform("あア", Keyword::FullSizeKana),
            "あア",
            "full-size kana are already full size"
        );
    }

    #[test]
    fn text_transform_never_panics_on_hostile_text() {
        let hostile = [
            "",
            "\u{0}",
            "\u{7}\u{1b}\u{7f}",
            "\u{200b}\u{200e}\u{feff}",
            "e\u{301}\u{301}\u{301}",
            "🇯🇵👩‍👩‍👧‍👦",
            "\u{10FFFF}",
            "ﬁﬂﬀ",
        ];
        for transform in [
            Keyword::None,
            Keyword::Capitalize,
            Keyword::Uppercase,
            Keyword::Lowercase,
            Keyword::FullWidth,
            Keyword::FullSizeKana,
        ] {
            for text in hostile {
                let _ = apply_text_transform(text, transform);
            }
            let long = "aあ ".repeat(5_000);
            let _ = apply_text_transform(&long, transform);
        }
    }

    fn ui_style(css: &str) -> TextStyle {
        TextStyle::from_computed(&style_for(css))
    }

    #[test]
    fn a_paragraph_lays_out_one_line_per_newline_and_sizes_to_the_widest() {
        let style = ui_style("label { font-size: 14px; }");
        let mut db = FontDatabase::new();
        let layout = super::TextLayout::build(
            "Hello\nHello world",
            &style,
            &mut db,
            None,
            super::WrapMode::None,
            super::Ellipsize::None,
        );

        assert_eq!(layout.line_count(), 2, "one line per newline");
        assert_eq!(layout.text(), "Hello\nHello world");

        let (w, h) = layout.size();
        assert!(w > 0.0 && h > 0.0, "a non-empty paragraph has extents");

        let short = super::TextLayout::build(
            "Hello",
            &style,
            &mut db,
            None,
            super::WrapMode::None,
            super::Ellipsize::None,
        );
        assert!(
            w > short.size().0,
            "the paragraph is as wide as its widest line ({w} vs {})",
            short.size().0
        );
        assert!(
            (h - short.size().1 * 2.0).abs() < 0.51,
            "two lines are two line boxes tall: {h} vs {}",
            short.size().1 * 2.0
        );
    }

    #[test]
    fn an_empty_string_lays_out_as_one_zero_width_line() {
        let style = ui_style("label { font-size: 14px; }");
        let mut db = FontDatabase::new();
        let layout = super::TextLayout::build(
            "",
            &style,
            &mut db,
            None,
            super::WrapMode::None,
            super::Ellipsize::None,
        );
        assert_eq!(
            layout.line_count(),
            1,
            "an empty label still has a line box"
        );
        assert_eq!(layout.size().0, 0.0);
        assert!(layout.size().1 > 0.0, "the line box keeps its height");
    }

    #[test]
    fn word_wrapping_breaks_at_spaces_and_never_exceeds_the_limit() {
        let style = ui_style("label { font-size: 14px; }");
        let mut db = FontDatabase::new();
        let one = super::TextLayout::build(
            "wrap",
            &style,
            &mut db,
            None,
            super::WrapMode::None,
            super::Ellipsize::None,
        );
        // Four short words, at a limit that fits about two of them.
        let limit = one.size().0 * 2.6;
        let wrapped = super::TextLayout::build(
            "wrap wrap wrap wrap",
            &style,
            &mut db,
            Some(limit),
            super::WrapMode::Word,
            super::Ellipsize::None,
        );
        assert!(
            wrapped.line_count() >= 2,
            "four words must not fit on one line at {limit}px"
        );
        assert!(
            wrapped.size().0 <= limit + 0.01,
            "no line may exceed the limit: {} > {limit}",
            wrapped.size().0
        );
        assert_eq!(
            wrapped.text(),
            "wrap wrap wrap wrap",
            "the source is intact"
        );
    }

    #[test]
    fn a_word_wider_than_the_line_stays_whole_under_word_and_breaks_under_word_char() {
        let style = ui_style("label { font-size: 14px; }");
        let mut db = FontDatabase::new();
        let long = "abcdefghijklmnopqrstuvwxyz";
        let narrow = super::TextLayout::build(
            "abcd",
            &style,
            &mut db,
            None,
            super::WrapMode::None,
            super::Ellipsize::None,
        )
        .size()
        .0;

        let word = super::TextLayout::build(
            long,
            &style,
            &mut db,
            Some(narrow),
            super::WrapMode::Word,
            super::Ellipsize::None,
        );
        assert_eq!(word.line_count(), 1, "Word never breaks inside a word");
        assert!(word.size().0 > narrow, "so it overflows instead");

        let word_char = super::TextLayout::build(
            long,
            &style,
            &mut db,
            Some(narrow),
            super::WrapMode::WordChar,
            super::Ellipsize::None,
        );
        assert!(
            word_char.line_count() > 1,
            "WordChar falls back to a cluster break"
        );
        assert!(word_char.size().0 <= narrow + 0.01);

        let ch = super::TextLayout::build(
            long,
            &style,
            &mut db,
            Some(narrow),
            super::WrapMode::Char,
            super::Ellipsize::None,
        );
        assert!(ch.line_count() > 1, "Char always breaks between clusters");
    }

    /// What follows a word too long for a line begins on the line that word
    /// ends on, and still breaks between words.
    ///
    /// Mutation check: have `break_paragraph` forget, after `break_overlong`,
    /// that the text can break behind the word; or hand that the space as well.
    #[test]
    fn text_after_an_overlong_word_breaks_between_words() {
        let style = ui_style("label { font-size: 14px; }");
        let mut db = FontDatabase::new();
        let long = "Donaudampfschifffahrtsgesellschaftskapitaen";
        for before in ["", "the "] {
            let source = format!("{before}{long} and its documentation in full length");
            for limit in 110..200 {
                let layout = super::TextLayout::build(
                    &source,
                    &style,
                    &mut db,
                    Some(limit as f32),
                    super::WrapMode::WordChar,
                    super::Ellipsize::None,
                );
                let lines: Vec<&str> = layout
                    .lines
                    .iter()
                    .map(|line| &source[line.range.clone()])
                    .collect();
                let word = before.len()..before.len() + long.len();
                for pair in layout.lines.windows(2) {
                    let (end, next) = (pair[0].range.end, pair[1].range.start);
                    let inside = end > word.start && end < word.end;
                    assert!(inside || next == end + 1, "{limit}: {lines:?}");
                }
                let words = |text: &str| text.split_whitespace().collect::<String>();
                assert_eq!(words(&lines.concat()), words(&source), "nothing is lost");
            }
        }
    }

    #[test]
    fn a_line_limit_ends_the_last_allowed_line_in_an_ellipsis() {
        let style = ui_style("label { font-size: 14px; }");
        let mut db = FontDatabase::new();
        let source = "alpha bravo charlie delta echo foxtrot golf hotel india juliet";
        let one = super::TextLayout::build(
            "alpha bravo",
            &style,
            &mut db,
            None,
            super::WrapMode::None,
            super::Ellipsize::None,
        );
        let limit = one.size().0 * 1.2;
        let free = super::TextLayout::build(
            source,
            &style,
            &mut db,
            Some(limit),
            super::WrapMode::Word,
            super::Ellipsize::End,
        );
        assert!(free.line_count() > 2, "the fixture wraps past the limit");

        let capped = super::TextLayout::build_marked(
            source,
            &[],
            &style,
            &mut db,
            super::Fit {
                width: Some(limit),
                wrap: super::WrapMode::Word,
                ellipsize: super::Ellipsize::End,
                max_lines: Some(2),
            },
        );
        assert_eq!(capped.line_count(), 2);
        assert!(capped.size().0 <= limit + 0.01);
        assert!(
            capped.display_line(1).ends_with('\u{2026}'),
            "the last line says the text goes on: {:?}",
            capped.display_line(1)
        );
        assert!(capped.size().1 < free.size().1);

        // A limit the text already fits within changes nothing.
        let roomy = super::TextLayout::build_marked(
            source,
            &[],
            &style,
            &mut db,
            super::Fit {
                width: Some(limit),
                wrap: super::WrapMode::Word,
                ellipsize: super::Ellipsize::End,
                max_lines: Some(free.line_count()),
            },
        );
        assert_eq!(roomy.line_count(), free.line_count());
        assert!(
            !roomy
                .display_line(roomy.line_count() - 1)
                .ends_with('\u{2026}')
        );

        // Short paragraphs: the limit drops whole later ones, and the last
        // line shown still says the text goes on, though it fits.
        let paragraphs = super::TextLayout::build_marked(
            "one\ntwo\nthree\nfour\nfive",
            &[],
            &style,
            &mut db,
            super::Fit {
                width: Some(limit),
                wrap: super::WrapMode::Word,
                ellipsize: super::Ellipsize::End,
                max_lines: Some(4),
            },
        );
        assert_eq!(paragraphs.line_count(), 4);
        assert_eq!(paragraphs.display_line(3), "four\u{2026}");
        assert_eq!(paragraphs.display_line(2), "three");

        // A start-ellipsizing label still marks the cut at the end of its
        // last line, and keeps that line's start.
        let start_mode = super::TextLayout::build_marked(
            "one\ntwo\nthree",
            &[],
            &style,
            &mut db,
            super::Fit {
                width: Some(limit),
                wrap: super::WrapMode::Word,
                ellipsize: super::Ellipsize::Start,
                max_lines: Some(2),
            },
        );
        assert_eq!(start_mode.display_line(1), "two\u{2026}");

        // Only blank lines dropped (a trailing newline, an empty last
        // paragraph): nothing to read was cut, so nothing is marked.
        for source in ["one\ntwo\n", "one\ntwo\n\n \n"] {
            let blank_tail = super::TextLayout::build_marked(
                source,
                &[],
                &style,
                &mut db,
                super::Fit {
                    width: Some(limit),
                    wrap: super::WrapMode::Word,
                    ellipsize: super::Ellipsize::End,
                    max_lines: Some(2),
                },
            );
            assert_eq!(blank_tail.line_count(), 2, "{source:?}");
            assert_eq!(blank_tail.display_line(1), "two", "{source:?}");
        }
    }

    /// Nor does it count for the width, which would push a right-to-left text
    /// past the edge: its end is on the left.
    ///
    /// Mutation check: have `ellipsize_line` measure the whole range, or return
    /// it.
    #[test]
    fn white_space_behind_a_line_that_fits_cuts_nothing() {
        let style = ui_style("label { font-size: 14px; }");
        let mut db = FontDatabase::new();
        let mut line = |source: &str, width, wrap| {
            super::TextLayout::build(source, &style, &mut db, width, wrap, super::Ellipsize::End)
        };
        for text in [
            "alpha bravo",
            "\u{5e9}\u{5dc}\u{5d5}\u{5dd} \u{5e2}\u{5d5}\u{5dc}\u{5dd}",
        ] {
            let limit = line(text, None, super::WrapMode::None).size().0 + 1.0;
            for wrap in [super::WrapMode::None, super::WrapMode::WordChar] {
                for behind in ["     ", "     \ntwo"] {
                    let shown = line(&format!("{text}{behind}"), Some(limit), wrap);
                    assert_eq!(shown.display_line(0), text, "{behind:?}");
                    assert!(shown.size().0 <= limit, "{text:?}, {behind:?}");
                }
            }
        }
    }

    #[test]
    fn ellipsizing_fits_the_limit_and_keeps_the_named_end() {
        let style = ui_style("label { font-size: 14px; }");
        let mut db = FontDatabase::new();
        let source = "alpha bravo charlie delta";
        let full = super::TextLayout::build(
            source,
            &style,
            &mut db,
            None,
            super::WrapMode::None,
            super::Ellipsize::None,
        );
        let limit = full.size().0 * 0.5;

        for mode in [
            super::Ellipsize::Start,
            super::Ellipsize::Middle,
            super::Ellipsize::End,
        ] {
            let cut = super::TextLayout::build(
                source,
                &style,
                &mut db,
                Some(limit),
                super::WrapMode::None,
                mode,
            );
            assert_eq!(cut.line_count(), 1, "{mode:?} does not add lines");
            assert!(
                cut.size().0 <= limit + 0.01,
                "{mode:?} must fit {limit}px, got {}",
                cut.size().0
            );
            assert_eq!(cut.text(), source, "{mode:?} leaves the source intact");
            assert!(
                cut.display_line(0).contains('\u{2026}'),
                "{mode:?} inserts an ellipsis: {:?}",
                cut.display_line(0)
            );
        }

        let end = super::TextLayout::build(
            source,
            &style,
            &mut db,
            Some(limit),
            super::WrapMode::None,
            super::Ellipsize::End,
        );
        assert!(
            end.display_line(0).starts_with("alpha"),
            "End keeps the head: {:?}",
            end.display_line(0)
        );
        let start = super::TextLayout::build(
            source,
            &style,
            &mut db,
            Some(limit),
            super::WrapMode::None,
            super::Ellipsize::Start,
        );
        assert!(
            start.display_line(0).ends_with("delta"),
            "Start keeps the tail: {:?}",
            start.display_line(0)
        );
    }

    #[test]
    fn ellipsized_carets_ignore_a_literal_ellipsis_in_the_source() {
        // A source that already contains '…' inside the retained head used to
        // fool the caret remapping, which located the *inserted* ellipsis with
        // `find` and so picked the literal one at byte 1.
        let style = ui_style("label { font-size: 14px; }");
        let mut db = FontDatabase::new();
        let source = "a\u{2026}bcdefghijklmnopqrstuvwx";
        let full = super::TextLayout::build(
            source,
            &style,
            &mut db,
            None,
            super::WrapMode::None,
            super::Ellipsize::None,
        );
        let limit = full.size().0 * 0.5;
        let cut = super::TextLayout::build(
            source,
            &style,
            &mut db,
            Some(limit),
            super::WrapMode::None,
            super::Ellipsize::End,
        );

        let display = cut.display_line(0);
        assert!(
            display.ends_with('\u{2026}'),
            "End appends one: {display:?}"
        );
        let keep = display.len() - '\u{2026}'.len_utf8();
        assert!(
            keep > "a\u{2026}".len(),
            "the kept head must span the literal ellipsis: {display:?}"
        );

        // Past the end of the visible line the caret is the end of the source;
        // the `find`-based remap returned `source.len() - keep + 1` instead.
        assert_eq!(
            cut.byte_at((limit * 4.0, 0.0)),
            source.len(),
            "the last caret maps to the end of the source"
        );
    }

    #[test]
    fn a_limit_narrower_than_the_ellipsis_yields_the_ellipsis_alone() {
        let style = ui_style("label { font-size: 14px; }");
        let mut db = FontDatabase::new();
        let cut = super::TextLayout::build(
            "alpha bravo",
            &style,
            &mut db,
            Some(0.5),
            super::WrapMode::None,
            super::Ellipsize::End,
        );
        assert_eq!(cut.display_line(0), "\u{2026}", "never an empty display");
        assert_eq!(cut.line_count(), 1);
    }

    #[test]
    fn a_caret_round_trips_through_its_own_rect() {
        let style = ui_style("label { font-size: 14px; }");
        let mut db = FontDatabase::new();
        let layout = super::TextLayout::build(
            "Hello world",
            &style,
            &mut db,
            None,
            super::WrapMode::None,
            super::Ellipsize::None,
        );

        let zero = layout.caret_rect(0);
        assert_eq!(zero.x, 0.0, "the caret before the first byte sits at x=0");
        assert!(zero.height > 0.0, "a caret is a line-height-tall sliver");

        let end = layout.caret_rect("Hello world".len());
        assert!(
            (end.x - layout.size().0).abs() < 0.51,
            "the caret past the last byte sits at the line's width: {} vs {}",
            end.x,
            layout.size().0
        );

        for byte in [0usize, 1, 5, 6, 11] {
            let rect = layout.caret_rect(byte);
            let back = layout.byte_at((rect.x + 0.01, rect.y + rect.height / 2.0));
            assert_eq!(back, byte, "byte_at must invert caret_rect at {byte}");
        }
    }

    #[test]
    fn a_point_past_the_end_of_a_line_lands_on_that_lines_last_byte() {
        let style = ui_style("label { font-size: 14px; }");
        let mut db = FontDatabase::new();
        let layout = super::TextLayout::build(
            "ab\ncd",
            &style,
            &mut db,
            None,
            super::WrapMode::None,
            super::Ellipsize::None,
        );
        let first = layout.caret_rect(0);
        assert_eq!(
            layout.byte_at((10_000.0, first.y + 1.0)),
            2,
            "end of line 1"
        );
        assert_eq!(layout.byte_at((-5.0, first.y + 1.0)), 0, "before line 1");
        assert_eq!(
            layout.byte_at((10_000.0, 10_000.0)),
            5,
            "below everything is the last byte"
        );
        assert_eq!(layout.line_of(4), 1, "byte 4 is on the second line");
    }

    /// The caret is drawn on the line that was clicked, past its end too.
    ///
    /// Mutation check: have `line_of` ask for `line.range.end > byte`.
    #[test]
    fn a_caret_at_the_end_of_a_line_is_on_that_line() {
        let style = ui_style("label { font-size: 14px; }");
        let mut db = FontDatabase::new();
        let mut build = |text: &str, width, wrap| {
            super::TextLayout::build(text, &style, &mut db, width, wrap, super::Ellipsize::None)
        };
        let layout = build("a\n\nb\n", None, super::WrapMode::None);
        let lines: Vec<usize> = (0..=5).map(|byte| layout.line_of(byte)).collect();
        assert_eq!(lines, [0, 0, 1, 2, 2, 3]);
        let layout = build("mum mum mum\nmum", Some(40.0), super::WrapMode::Word);
        assert!(layout.line_count() > 2, "it wraps");
        for index in 0..layout.line_count() {
            let line = &layout.lines[index];
            let byte = layout.byte_at((10_000.0, line.top + 1.0));
            assert_eq!(byte, line.range.end);
            let caret = layout.caret_rect(byte);
            assert_eq!((caret.y, caret.x), (line.top, line.width), "line {index}");
        }
        // Nothing between the lines: one byte, two places; it is the start.
        let layout = build("mmmmmmmmmmmm", Some(40.0), super::WrapMode::Char);
        let second = layout.lines[1].range.start;
        assert_eq!(layout.lines[0].range.end, second);
        assert_eq!(layout.line_of(second), 1);
    }

    #[test]
    fn a_selection_yields_one_rect_per_covered_line() {
        let style = ui_style("label { font-size: 14px; }");
        let mut db = FontDatabase::new();
        let layout = super::TextLayout::build(
            "abc\ndef",
            &style,
            &mut db,
            None,
            super::WrapMode::None,
            super::Ellipsize::None,
        );
        assert_eq!(
            layout.selection_rects(0..0).len(),
            0,
            "an empty range is empty"
        );
        assert_eq!(layout.selection_rects(1..2).len(), 1, "within one line");
        let across = layout.selection_rects(1..6);
        assert_eq!(across.len(), 2, "one rect per covered line");
        assert!(across[0].y < across[1].y, "top-first");
        assert!(across[0].width > 0.0 && across[1].width > 0.0);
        // An out-of-range end must be clamped, not panic.
        assert_eq!(layout.selection_rects(0..99_999).len(), 2);
    }

    #[test]
    fn grapheme_movement_steps_over_combining_marks_and_clamps_at_the_ends() {
        let style = ui_style("label { font-size: 14px; }");
        let mut db = FontDatabase::new();
        // "e" + combining acute, then a flag (two regional indicators).
        let text = "e\u{0301}x\u{1F1EF}\u{1F1F5}";
        let layout = super::TextLayout::build(
            text,
            &style,
            &mut db,
            None,
            super::WrapMode::None,
            super::Ellipsize::None,
        );

        assert_eq!(layout.next_grapheme(0), 3, "e + U+0301 is one cluster");
        assert_eq!(layout.next_grapheme(3), 4, "then the ASCII x");
        assert_eq!(
            layout.next_grapheme(4),
            text.len(),
            "the flag is one cluster"
        );
        assert_eq!(layout.next_grapheme(text.len()), text.len(), "clamped");

        assert_eq!(layout.prev_grapheme(text.len()), 4);
        assert_eq!(layout.prev_grapheme(4), 3);
        assert_eq!(layout.prev_grapheme(3), 0);
        assert_eq!(layout.prev_grapheme(0), 0, "clamped");

        // A byte in the middle of a cluster must not panic and must not slice
        // through a char boundary.
        assert_eq!(layout.next_grapheme(1), 3);
        assert_eq!(layout.prev_grapheme(2), 0);
    }

    #[test]
    fn word_movement_lands_on_word_starts_the_way_ctrl_arrow_does() {
        let style = ui_style("label { font-size: 14px; }");
        let mut db = FontDatabase::new();
        let text = "alpha  bravo charlie";
        let layout = super::TextLayout::build(
            text,
            &style,
            &mut db,
            None,
            super::WrapMode::None,
            super::Ellipsize::None,
        );

        assert_eq!(layout.next_word(0), 7, "past 'alpha' and both spaces");
        assert_eq!(layout.next_word(7), 13, "to 'charlie'");
        assert_eq!(layout.next_word(13), text.len(), "to the end");
        assert_eq!(layout.next_word(text.len()), text.len(), "clamped");

        assert_eq!(layout.prev_word(text.len()), 13);
        assert_eq!(layout.prev_word(13), 7);
        assert_eq!(layout.prev_word(7), 0);
        assert_eq!(layout.prev_word(0), 0, "clamped");
    }

    #[test]
    fn markup_extracts_bold_italic_and_span_attributes() {
        let (plain, spans) = super::parse_markup(
            "a<b>bold</b>c<i>it</i><span foreground=\"#ff0000\" weight=\"700\" \
             size=\"20\">red</span>",
        );
        assert_eq!(plain, "aboldcitred", "tags are removed from the text");

        let bold = spans
            .iter()
            .find(|s| s.weight == Some(700.0))
            .expect("a bold span");
        assert_eq!(bold.range, 1..5, "'bold' at bytes 1..5");
        assert!(!bold.italic);

        let italic = spans.iter().find(|s| s.italic).expect("an italic span");
        assert_eq!(italic.range, 6..8);

        let coloured = spans
            .iter()
            .find(|s| s.color.is_some())
            .expect("a coloured span");
        assert_eq!(coloured.range, 8..11);
        assert_eq!(
            coloured.color.map(|c| (c.r, c.g, c.b)),
            Some((1.0, 0.0, 0.0))
        );
        assert_eq!(coloured.weight, Some(700.0));
        assert_eq!(coloured.size_px, Some(20.0));
    }

    /// Mutation check: have `read_tag` skip spaces before the name, take a
    /// name that goes on past it, or end a tag at any `>`; or have
    /// `parse_markup` open an empty tag.
    #[test]
    fn only_what_is_a_tag_is_read_as_one() {
        for (markup, text) in [
            ("5 < 6 and 7 > 3", "5 < 6 and 7 > 3"),
            ("<  b>x</b>", "<  b>x"),
            (
                "<\u{3000}span foreground='red'>x",
                "<\u{3000}span foreground='red'>x",
            ),
            ("<ann@example.org> <>", "<ann@example.org> <>"),
            ("a <<b>b</b>>", "a <b>"),
            ("<a href='x>y'>z</a>", "z"),
            ("<a href='x>y</a>", "<a href='x>y"),
            ("<b/>x<a href='y'/>z<span size='90' />w", "xzw"),
            ("<B>x</B\n>", "x"),
            ("<my-tag>a</my-tag><x:y z='1'>b</x:y><a_b/>c", "abc"),
            (
                "<https://example.org> <a-> <a:> <a--b>",
                "<https://example.org> <a-> <a:> <a--b>",
            ),
            ("a<!-- <b>no</b> > -->b<!---->c", "abc"),
            ("a <!-- b <i>c</i>", "a <!-- b c"),
            ("a <!- b --> <!b>", "a <!- b --> <!b>"),
        ] {
            assert_eq!(super::parse_markup(markup).0, text, "{markup}");
        }
        let (_, spans) = super::parse_markup("<b/>x<a href='y'/>z<span size='90' />w");
        assert_eq!(spans, []);
    }

    /// Mutation check: look for the end of every comment anew.
    #[test]
    fn comments_that_never_end_take_no_time() {
        let started = std::time::Instant::now();
        let markup = "<!--".repeat(1 << 18);
        assert_eq!(super::parse_markup(&markup).0, markup);
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
    }

    /// Mutation check: store the `href` as it is written, or read a `<span>`'s
    /// values so.
    #[test]
    fn an_attribute_is_what_its_entities_stand_for() {
        let link = |markup: &str| {
            let (_, spans) = super::parse_markup(markup);
            spans[0].link.as_deref().map(str::to_owned)
        };
        for (href, address) in [
            ("https://x.org/?a=1&amp;b=2", "https://x.org/?a=1&b=2"),
            ("https://x.org/?a=1&b=2", "https://x.org/?a=1&b=2"),
            ("https://x.org/?q=a>b", "https://x.org/?q=a>b"),
            ("&quot;&#xe9;&lt;", "\"\u{e9}<"),
            ("", ""),
        ] {
            let markup = format!("<a href=\"{href}\">link</a>");
            assert_eq!(link(&markup).as_deref(), Some(address), "{href}");
        }
        assert_eq!(link("<a>link</a>").as_deref(), Some(""));
        let (_, spans) = super::parse_markup("<span foreground='&#35;ff0000'>x</span>");
        assert!(spans[0].color.is_some());
    }

    #[test]
    fn markup_entities_are_decoded_and_unknown_tags_are_dropped() {
        let (plain, spans) = super::parse_markup("5 &lt; 6 &amp; <tt>x</tt>&gt;");
        assert_eq!(plain, "5 < 6 & x>", "entities decode, unknown tags vanish");
        assert_eq!(spans, [], "an unknown tag contributes no span");
    }

    #[test]
    fn decode_entity_truncation_stays_on_a_char_boundary() {
        // 13 bytes: '&' followed by six 2-byte 'é' characters, no ';' present.
        // Byte offset 12 (the old fixed truncation length) lands mid-'é'; the
        // truncation must snap back to a char boundary instead of panicking.
        let hostile = format!("&{}", "\u{00e9}".repeat(6));
        let (plain, spans) = super::parse_markup(&hostile);
        assert_eq!(
            plain, hostile,
            "stray '&' with no entity is copied through verbatim"
        );
        assert!(spans.is_empty());
    }

    #[test]
    fn markup_never_panics_on_hostile_input() {
        // Unclosed, mismatched, nested past any sane depth, invalid attribute
        // values, lone angle brackets, and a non-ASCII payload — none of these
        // may panic or slice through a char boundary.
        let hostile = [
            "<b>",
            "</b>",
            "<b><i></b></i>",
            "<span foreground=\"not-a-colour\" size=\"NaN\" weight=\"-3\">x</span>",
            "<span foreground=>x",
            // Six bytes, not six digits.
            "<span foreground='#\u{00e9}\u{20ac}a'>x</span>",
            "<span foreground='#a\u{00e9}\u{00e9}b'>x</span>",
            "a < b > c",
            "&notanentity; &#; &#xZZ;",
            "<b>\u{00e9}\u{0301}\u{1F1EF}\u{1F1F5}</b>",
            "&\u{00e9}\u{00e9}\u{00e9}\u{00e9}\u{00e9}\u{00e9}",
            &"<b>".repeat(5_000),
            &format!("<b>{}</b>", "\u{00e9}".repeat(10_000)),
            // Multi-byte whitespace between '<' and the tag name: the attribute
            // slice must not be recomputed from a whitespace-skipped length.
            "<\u{3000}\u{3000}span foreground='red'>x</span>",
            "<\u{2028}span foreground='red'>x</span>",
            "<\u{3000}>x",
            "<\u{3000}\u{3000}>x",
            "</\u{3000}span>",
        ];
        for input in hostile {
            let (plain, spans) = super::parse_markup(input);
            assert!(plain.is_char_boundary(plain.len()));
            for span in &spans {
                assert!(
                    span.range.start <= span.range.end && span.range.end <= plain.len(),
                    "span {:?} out of range for {:?}",
                    span.range,
                    plain
                );
                assert!(plain.is_char_boundary(span.range.start));
                assert!(plain.is_char_boundary(span.range.end));
            }
        }
    }

    /// Mutation check: drop the digits check in `parse_markup_color`.
    #[test]
    fn a_colour_is_hex_digits_only() {
        for value in ["#+5+5+5", "#-1-1-1", "#ff 0 0"] {
            let (_, spans) = super::parse_markup(&format!("<span foreground='{value}'>x</span>"));
            assert_eq!(spans, [], "{value}");
        }
    }

    #[test]
    fn nested_markup_adds_up_and_comes_back() {
        let (plain, spans) = super::parse_markup("a<b>b<u>c<i>d</i></u>e</b><a href='x'>f</a>g");
        assert_eq!(plain, "abcdefg");
        let looks: Vec<_> = spans
            .iter()
            .map(|s| (s.range.clone(), s.weight, s.italic, s.underline))
            .collect();
        assert_eq!(
            looks,
            [
                (1..2, Some(700.0), false, false),
                (2..3, Some(700.0), false, true),
                (3..4, Some(700.0), true, true),
                (4..5, Some(700.0), false, false),
                (5..6, None, false, true),
            ]
        );
    }

    /// Mutation check: have `MarkupRuns::close` pop the innermost tag, or
    /// drop its `ignored` arm.
    #[test]
    fn a_closing_tag_ends_only_its_own() {
        let looks = |markup: &str| -> Vec<_> {
            let (_, spans) = super::parse_markup(markup);
            let look = |s: &super::MarkupSpan| (s.range.clone(), s.weight.is_some(), s.italic);
            spans.iter().map(look).collect()
        };
        assert_eq!(
            looks("<b>x<i>y</b>z</i>"),
            [(0..1, true, false), (1..2, true, true), (2..3, false, true)]
        );
        assert_eq!(looks("<b>x</i>y</b>"), [(0..2, true, false)]);
        // A tag too deep to count does not end one that did.
        let deep = "<b>".repeat(super::MARKUP_MAX_DEPTH);
        let mixed = deep.replacen("<b>", "<i>", 1);
        assert_eq!(looks(&format!("{mixed}<i>x</i>y")), [(0..2, true, true)]);
        assert_eq!(
            looks(&format!("{mixed}<b>x</i>y")),
            [(0..1, true, true), (1..2, true, false)]
        );
    }

    /// Mutation check: end `markup_attributes` at a value without quotes.
    #[test]
    fn attributes_are_read_with_and_without_quotes() {
        let read = |s: &'static str| super::markup_attributes(s).collect::<Vec<_>>();
        assert_eq!(
            read(r#" a=1 on b = "2 3" c='4"' d="#),
            [("a", "1"), ("b", "2 3"), ("c", "4\""), ("d", "")]
        );
        assert_eq!(read("a='1' b='2"), [("a", "1")]);
        assert_eq!(read("no values"), []);
    }

    fn marked(
        markup: &str,
        fonts: &mut FontDatabase,
        width: Option<f32>,
        ellipsize: super::Ellipsize,
    ) -> super::TextLayout {
        let (plain, spans) = super::parse_markup(markup);
        let fit = super::Fit {
            width,
            wrap: if ellipsize == super::Ellipsize::None {
                super::WrapMode::Word
            } else {
                super::WrapMode::None
            },
            ellipsize,
            max_lines: None,
        };
        super::TextLayout::build_marked(&plain, &spans, &ui_style(""), fonts, fit)
    }

    /// The pixels of `layout`, drawn in black on white with its top left at
    /// (4, 4).
    fn painted(layout: &super::TextLayout) -> Vec<Vec<[u8; 3]>> {
        const SIDE: i32 = 200;
        let mut surface =
            skia_rs_safe::canvas::Surface::new_raster_n32_premul(SIDE, SIDE).expect("a surface");
        {
            let mut canvas = surface.canvas();
            canvas.clear(skia_rs_safe::core::Color::WHITE);
            layout.draw(
                &mut canvas,
                (4.0, 4.0),
                super::Rgba {
                    r: 0.0,
                    g: 0.0,
                    b: 0.0,
                    a: 1.0,
                },
            );
        }
        (0..SIDE)
            .map(|y| {
                (0..SIDE)
                    .map(|x| {
                        let c = surface.pixel_buffer().get_pixel(x, y).expect("inside");
                        [c.red(), c.green(), c.blue()]
                    })
                    .collect()
            })
            .collect()
    }

    fn ink(rows: &[Vec<[u8; 3]>]) -> u32 {
        rows.iter().flatten().map(|p| u32::from(255 - p[1])).sum()
    }

    /// Mutation check: draw every run in the layout's colour; skip the
    /// underline; shape every run with the paragraph's own face.
    #[test]
    fn marked_text_is_drawn_as_marked() {
        let mut fonts = FontDatabase::new();
        let none = super::Ellipsize::None;
        let mut paint = |markup: &str| painted(&marked(markup, &mut fonts, None, none));
        let plain = paint("Hill mill");
        assert!(ink(&plain) > 0, "a font is installed");

        let red = paint("Hill <span foreground='#ff0000'>mill</span>");
        let reds = |x: usize| red.iter().any(|row| row[x][0] == 255 && row[x][1] < 100);
        let first_red = (0..200).find(|&x| reds(x)).expect("some of it is red");
        for (y, row) in red.iter().enumerate() {
            assert_eq!(row[..first_red - 1], plain[y][..first_red - 1], "row {y}");
        }

        let bold = paint("<b>Hill mill</b>");
        assert!(ink(&bold) > ink(&plain) * 11 / 10, "bold is heavier");
        assert_ne!(paint("<i>Hill mill</i>"), plain, "italic is not upright");

        let under = paint("<u>Hill mill</u>");
        let whole = |rows: &[Vec<[u8; 3]>]| {
            rows.iter()
                .filter(|row| row[5..25].iter().all(|p| p[1] < 100))
                .count()
        };
        assert_eq!(whole(&plain), 0);
        assert!(
            whole(&under) >= 1,
            "a line runs under the words and the gap"
        );
    }

    /// A font with one face only is still told apart.
    ///
    /// Mutation check: leave out `embolden` or `slant` in `Look::new`.
    #[test]
    fn a_font_without_a_bold_or_an_italic_has_them_made_up() {
        let mut fonts = FontDatabase::new();
        fonts.fontconfig = None;
        let none = super::Ellipsize::None;
        let mut paint = |markup: &str| painted(&marked(markup, &mut fonts, None, none));
        let plain = paint("Hill mill");
        if ink(&plain) == 0 {
            eprintln!("no font on the probe list; skipped");
            return;
        }
        assert!(ink(&paint("<b>Hill mill</b>")) > ink(&plain) * 11 / 10);
        assert_ne!(paint("<i>Hill mill</i>"), plain);
    }

    /// A variable font's bold is another instance of the same face, which is as
    /// good as the same: only the default instance is ever loaded. It is
    /// made up for a paragraph that is bold itself as for a span, and once.
    ///
    /// Mutation check: compare the whole face in `Look::new`; compare with the
    /// paragraph's face; leave either out for the paragraph's own look.
    #[test]
    fn a_bold_or_italic_from_the_same_file_is_made_up_once() {
        use super::{Look, MarkupSpan, Styled};
        let mut fonts = FontDatabase::new();
        let base = ui_style("");
        let styled = |weight, style| TextStyle {
            weight,
            style,
            ..base.clone()
        };
        let (upright, italic) = (FontStyle::Normal, FontStyle::Italic);
        // One file for the upright weights, one for the italic ones.
        for (index, (weight, slope, path)) in [
            (400.0, upright, "/upright.ttf"),
            (700.0, upright, "/upright.ttf"),
            (400.0, italic, "/italic.ttf"),
            (700.0, italic, "/italic.ttf"),
        ]
        .into_iter()
        .enumerate()
        {
            let face = FontFace {
                path: path.into(),
                index: (index as i32) << 16,
                family: String::new(),
            };
            let key = super::match_cache_key(&styled(weight, slope).query());
            fonts.faces.insert(key, Some(face));
        }
        let made_up = |look: &Look| (look.embolden, look.slant);
        let bold = MarkupSpan {
            range: 0..1,
            weight: Some(700.0),
            ..MarkupSpan::default()
        };
        let lean = MarkupSpan {
            range: 0..1,
            italic: true,
            ..MarkupSpan::default()
        };
        for (weight, slope, own, with_bold, with_lean) in [
            (400.0, upright, false, true, false),
            (700.0, upright, true, true, true),
            (400.0, italic, false, true, false),
            (700.0, italic, true, true, true),
        ] {
            let style = styled(weight, slope);
            for (span, embolden) in [(&bold, with_bold), (&lean, with_lean)] {
                let styled = Styled::new("ab", std::slice::from_ref(span), &style, &mut fonts);
                assert_eq!(made_up(styled.look(0)), (embolden, false), "{span:?}");
                assert_eq!(made_up(styled.look(1)), (own, false), "{weight} {slope:?}");
            }
        }
        // A bold of its own, and no italic.
        for (weight, path) in [(400.0, "/upright.ttf"), (700.0, "/bold.ttf")] {
            for slope in [upright, italic] {
                let face = FontFace {
                    path: path.into(),
                    index: 0,
                    family: String::new(),
                };
                let key = super::match_cache_key(&styled(weight, slope).query());
                fonts.faces.insert(key, Some(face));
            }
        }
        let own = Look::new(styled(700.0, upright), &mut fonts);
        assert_eq!(made_up(&own), (false, false));
        let own = Look::new(styled(700.0, italic), &mut fonts);
        assert_eq!(made_up(&own), (false, true));
        // Another face of a collection is one of its own.
        let key = super::match_cache_key(&styled(700.0, upright).query());
        let face = FontFace {
            path: "/upright.ttf".into(),
            index: 1,
            family: String::new(),
        };
        fonts.faces.insert(key, Some(face));
        let own = Look::new(styled(700.0, upright), &mut fonts);
        assert_eq!(made_up(&own), (false, false));
    }

    /// Wrapping, ellipsizing, carets and drawing measure what is drawn: the
    /// bold text, not the same text in the regular face.
    ///
    /// Mutation check: measure with the first look in `Styled::width`, or
    /// leave `x` out of `caret_table`.
    #[test]
    fn marked_text_is_measured_as_it_is_drawn() {
        let mut fonts = FontDatabase::new();
        let none = super::Ellipsize::None;
        let words = "minimum mumming minimum mumming";
        let mixed = format!("ii <b>{words}</b> <i>{words}</i> ii");
        let one_line = marked(&mixed, &mut fonts, None, none);
        let bold = marked(&format!("<b>{words}</b>"), &mut fonts, None, none);
        let plain = marked(words, &mut fonts, None, none);
        assert!(bold.size().0 > plain.size().0, "bold is wider here");

        for width in (20..700).step_by(7) {
            let width = width as f32;
            let wrapped = marked(&mixed, &mut fonts, Some(width), none);
            for line in &wrapped.lines {
                let text = wrapped.text[line.range.clone()].trim_end();
                if text.contains(' ') {
                    assert!(line.width <= width + 0.01, "{text:?} in {width}");
                }
            }
            for mode in [
                super::Ellipsize::Start,
                super::Ellipsize::Middle,
                super::Ellipsize::End,
            ] {
                let cut = marked(&mixed, &mut fonts, Some(width), mode);
                assert!(cut.size().0 <= width + 0.01, "{mode:?} in {width}");
            }
        }

        for layout in [
            &one_line,
            &marked(&mixed, &mut fonts, Some(120.0), none),
            &marked(&mixed, &mut fonts, Some(120.0), super::Ellipsize::Middle),
        ] {
            for line in &layout.lines {
                let mut x = 0.0;
                for run in &line.runs {
                    assert!((run.x - x).abs() < 0.01, "runs follow each other");
                    x += run.width;
                }
                assert!((x - line.width).abs() < 0.01);
                assert_eq!(line.carets.first(), Some(&(line.range.start, 0.0)));
                let last = line.carets.last().expect("a caret");
                assert_eq!(last.0, line.range.end);
                assert!((last.1 - line.width).abs() < 0.01, "the last caret ends it");
                assert!(
                    line.carets.windows(2).all(|w| w[0].0 <= w[1].0),
                    "carets keep the text's order"
                );
            }
        }
    }

    /// Mutation check: match an italic's face with the upright style.
    #[test]
    fn an_italic_is_the_fonts_own_where_it_has_one() {
        let mut fonts = FontDatabase::new();
        let style = ui_style("");
        let italic = TextStyle {
            style: FontStyle::Italic,
            ..style.clone()
        };
        let upright = fonts.match_face(&style.query());
        let own = fonts.match_face(&italic.query());
        let layout = marked("<i>x</i>", &mut fonts, None, super::Ellipsize::None);
        let run = &layout.lines[0].runs[0];
        assert_eq!(Some(&run.shaped.face), own.as_ref());
        assert_eq!(run.slant, own == upright, "leant only if there is none");
    }

    /// Two sizes on a line share a baseline, and a size from elsewhere never
    /// makes a line taller.
    ///
    /// Mutation check: keep the first run's height for the line; take a
    /// span's size as it is.
    #[test]
    fn a_line_has_room_for_its_largest_run() {
        let mut fonts = FontDatabase::new();
        let none = super::Ellipsize::None;
        let mut size = |markup: &str| marked(markup, &mut fonts, None, none);
        let plain = size("Hill");
        let mixed = size("<span size='6'>Hill</span> mill");
        assert!((mixed.size().1 - plain.size().1).abs() < 0.5);
        let line = &mixed.lines[0];
        assert!(line.runs[0].shaped.size_px < line.runs[1].shaped.size_px);
        for run in &line.runs {
            let metrics = &run.shaped.metrics;
            assert!(line.baseline - metrics.ascent >= -0.01, "cut off above");
            assert!(line.baseline + metrics.descent <= line.height + 0.01);
        }
        assert_eq!(size("<span size='4000'>Hill</span>").size(), plain.size());
    }

    #[test]
    fn spans_that_do_not_fit_the_text_are_passed_over() {
        let mut fonts = FontDatabase::new();
        let span = |range| super::MarkupSpan {
            range,
            underline: true,
            ..Default::default()
        };
        // Inside a char, backwards, past the end, over the one before.
        #[allow(clippy::reversed_empty_ranges)]
        let spans = [span(1..3), span(3..2), span(2..4), span(3..5), span(4..99)];
        let fit = super::Fit {
            width: None,
            wrap: super::WrapMode::None,
            ellipsize: super::Ellipsize::None,
            max_lines: None,
        };
        let text = "\u{00e9}bcdef";
        let layout = super::TextLayout::build_marked(text, &spans, &ui_style(""), &mut fonts, fit);
        let under: Vec<bool> = layout.lines[0].runs.iter().map(|r| r.underline).collect();
        assert_eq!(under, [false, true, false]);
        assert_eq!(layout.line_display, [text]);
    }

    /// Mutation check: drop `mid_word`, or leave the rest of the piece behind
    /// the word uncapitalized with it.
    #[test]
    fn capitalize_takes_no_letter_inside_a_word_for_its_first() {
        let mut fonts = FontDatabase::new();
        let mut width = |markup: &str, css: &str, max: Option<f32>| {
            let (text, spans) = super::parse_markup(markup);
            let fit = super::Fit {
                width: max,
                wrap: super::WrapMode::Char,
                ellipsize: super::Ellipsize::None,
                max_lines: None,
            };
            let style = ui_style(css);
            let layout = super::TextLayout::build_marked(&text, &spans, &style, &mut fonts, fit);
            let widths: Vec<f32> = layout.lines.iter().map(|line| line.width).collect();
            let ends = layout
                .lines
                .iter()
                .map(|line| line.carets.last().map(|c| c.1));
            assert!(ends.eq(widths.iter().map(|w| Some(*w))), "carets agree");
            widths
        };
        let capitalize = "label { text-transform: capitalize; }";
        for (markup, shown) in [
            ("m<u>mmm mm</u> m'<u>m</u>", "M<u>mmm Mm</u> M'<u>m</u>"),
            ("'<u>mm</u>", "'<u>Mm</u>"),
            ("mm-<u>mm</u>", "Mm-<u>Mm</u>"),
        ] {
            let (got, want) = (width(markup, capitalize, None), width(shown, "", None));
            assert!(
                (got[0] - want[0]).abs() < 0.01,
                "{markup}: {got:?} {want:?}"
            );
        }
        // Nor on the next line of a word that has more than one.
        let lines = width("wwwwwwww", capitalize, Some(40.0));
        let plain = width("wwwwwwww", "", Some(40.0));
        assert!(lines.len() > 1 && lines[0] != plain[0]);
        assert_eq!(lines[1], plain[1]);
    }

    /// Each family is there once, and in the order it is shown in.
    // Mutation checks: do not sort; do not drop what is there already.
    #[cfg(feature = "fontconfig")]
    #[test]
    fn every_font_family_is_listed_once() {
        let families = super::font_families();
        assert!(!families.is_empty(), "every test needs a font");
        let keys: Vec<_> = families
            .iter()
            .map(|name| (name.to_lowercase(), name))
            .collect();
        assert!(keys.is_sorted_by(|a, b| a < b), "{families:?}");
    }

    /// A long line is shaped once, and not again for every letter of it. Drawn, it is as if all of
    /// it was, wherever it is moved to; what is asked of it is right.
    // Mutation checks: shape each prefix for its caret; draw the first glyphs alone; have what is
    // left out begin a letter too soon.
    #[test]
    fn a_long_line_takes_no_time() {
        use crate::css::value::Rgba;
        use crate::text::{Ellipsize, TextLayout, WrapMode};
        use skia_rs_safe::canvas::Surface;
        let style = ui_style("label { font-size: 14px; }");
        let mut fonts = FontDatabase::new();
        for text in ["x".repeat(60_000), "wörd €uro ".repeat(4_615)] {
            let begun = std::time::Instant::now();
            let line = TextLayout::build(
                &text,
                &style,
                &mut fonts,
                None,
                WrapMode::None,
                Ellipsize::None,
            );
            // It was minutes.
            assert!(begun.elapsed() < std::time::Duration::from_secs(5));
            // The one before it is not kept.
            assert_eq!(fonts.shape_cache_len(), 1);
            for at in [0, 1, 299, 30_000, text.len() - 1, text.len()] {
                let at = crate::widgets::edit::clamp_to_boundary(&text, at);
                let x = line.caret_rect(at).x;
                assert_eq!(line.byte_at((x, 3.0)), at);
                if at > 0 {
                    assert_eq!(line.selection_rects(0..at)[0].width, x);
                }
            }
            // The same part of it, on a surface that has room for no more and in one with more.
            let drawn = |width: i32, from: usize| {
                let mut surface = Surface::new_raster_n32_premul(width, 30).expect("a surface");
                let mut canvas = surface.canvas();
                let x = -line.caret_rect(from).x.floor();
                line.draw(
                    &mut canvas,
                    (x + (width - 100) as f32 / 2.0, 4.0),
                    Rgba {
                        r: 0.0,
                        g: 0.0,
                        b: 0.0,
                        a: 1.0,
                    },
                );
                drop(canvas);
                let row = (width * 4) as usize;
                let left = ((width - 100) / 2 * 4) as usize;
                let pixels = surface.pixels();
                let rows = pixels.chunks(row).map(|row| row[left..left + 400].to_vec());
                rows.collect::<Vec<_>>()
            };
            for from in [0, 2550, 30_000] {
                let narrow = drawn(100, from);
                let wide = drawn(6000, from);
                let pairs = narrow.iter().flatten().zip(wide.iter().flatten());
                // Far to the right, places are not as fine.
                let most = pairs.map(|(one, other)| one.abs_diff(*other)).max();
                assert!(most.is_some_and(|it| it < 16), "{from}: {most:?}");
                assert!(narrow.iter().flatten().any(|it| *it != 0), "{from}");
            }
        }
    }

    /// Where the caret can be is where the letters are, also if those are not the ones of the
    /// text, or one is drawn for two.
    // Mutation checks: count in the bytes of the text; leave out what is between two that are
    // drawn as one.
    #[test]
    fn a_caret_is_between_the_letters_as_they_are_drawn() {
        use crate::text::{Ellipsize, TextLayout, WrapMode};
        use unicode_segmentation::UnicodeSegmentation;
        let mut fonts = FontDatabase::new();
        for (css, text, same) in [
            ("text-transform: uppercase;", "straße aßb", "STRASSE ASSB"),
            ("text-transform: capitalize;", "ßa ßa o'er", "SSa SSa O'er"),
            ("text-transform: full-width;", "ab c", "ａｂ\u{3000}ｃ"),
            ("text-transform: lowercase;", "İX ΑΣ", "i\u{307}x ας"),
            ("letter-spacing: 3px;", "a\u{301}bc", "a\u{301}bc"),
        ] {
            let mut lay_out = |css: &str, text: &str| {
                let (wrap, ellipsize) = (WrapMode::None, Ellipsize::None);
                let style = ui_style(&format!("label {{ {css} }}"));
                TextLayout::build(text, &style, &mut fonts, None, wrap, ellipsize)
            };
            let line = lay_out(css, text);
            let plain = if css.starts_with("text-transform") {
                ""
            } else {
                css
            };
            let same = lay_out(plain, same);
            assert_eq!(line.size(), same.size(), "{css}");
            let places = |line: &TextLayout| {
                let carets = &line.lines[0].carets;
                carets.iter().map(|it| it.1).collect::<Vec<_>>()
            };
            let (own, all) = (places(&line), places(&same));
            assert_eq!(own.len(), text.graphemes(true).count() + 1);
            assert!(
                own.is_sorted() && own.iter().all(|x| all.contains(x)),
                "{css}: {own:?} {all:?}"
            );
            assert_eq!(own.last(), Some(&line.size().0));
        }
        // One glyph for three letters, and then one for one.
        let mut shaped = super::ShapedText {
            higher: (0.0, 0.0),
            blobs: Vec::new(),
            metrics: super::TextMetrics {
                width: 40.0,
                ascent: 0.0,
                descent: 0.0,
                line_height: 0.0,
            },
            face: FontFace {
                path: std::path::PathBuf::new(),
                index: 0,
                family: String::new(),
            },
            size_px: 10.0,
            advances: vec![(0, 30.0, 0.0), (3, 10.0, 30.0)],
        };
        let ends = [(1, 1), (2, 2), (3, 3), (4, 4)];
        assert_eq!(shaped.reach(&ends), [10.0, 20.0, 30.0, 40.0]);
        // Two for one letter with its accent.
        shaped.advances = vec![(0, 25.0, 0.0), (1, 5.0, 25.0), (3, 10.0, 30.0)];
        assert_eq!(shaped.reach(&ends[2..]), [30.0, 40.0]);
    }

    /// A text with something put in it, of which one paragraph is laid out, is as if all of it were.
    // Mutation checks: leave what comes after where it was, across or down; take the wrong lines
    // for those of the paragraph; lay out all of it.
    #[test]
    fn a_replaced_part_of_a_text_is_as_if_it_were_laid_out_anew() {
        use super::{Ellipsize, TextLayout, WrapMode};
        let style = ui_style("label { font-size: 14px; }");
        let mut fonts = FontDatabase::new();
        let text = "first\n\nalpha bravo charlie\nlast of them\n";
        for (width, wrap) in [(None, WrapMode::None), (Some(60.0), WrapMode::WordChar)] {
            for range in [
                0..0,
                2..4,
                6..6,
                7..7,
                13..13,
                13..18,
                3..9,
                26..26,
                27..27,
                40..40,
            ] {
                for new in ["", "wide words", "two\nlines"] {
                    let whole = [&text[..range.start], new, &text[range.end..]].concat();
                    let mut of = |text: &str| {
                        TextLayout::build(text, &style, &mut fonts, width, wrap, Ellipsize::None)
                    };
                    let (base, expected) = (of(text), of(&whole));
                    let fit = (width, wrap);
                    let got = base.replaced(range.clone(), new, &style, &mut fonts, fit);
                    let at = format!("{range:?} {new:?} {width:?}");
                    assert_eq!(got.text(), whole, "{at}");
                    assert_eq!(got.size(), expected.size(), "{at}");
                    assert_eq!(got.line_display, expected.line_display, "{at}");
                    for byte in 0..=whole.len() {
                        assert_eq!(got.line_of(byte), expected.line_of(byte), "{at} {byte}");
                        let caret = got.caret_rect(byte);
                        assert_eq!(caret, expected.caret_rect(byte), "{at} {byte}");
                    }
                }
            }
        }
        // The others are not looked at.
        let mut build = |text: &str| {
            let (wrap, ellipsize) = (WrapMode::None, Ellipsize::None);
            TextLayout::build(text, &style, &mut fonts, None, wrap, ellipsize)
        };
        let base = build("first\nsecond");
        fonts.clear_caches();
        let _ = base.replaced(2..2, "x", &style, &mut fonts, (None, WrapMode::None));
        assert!(fonts.has_shaped("fixrst") && !fonts.has_shaped("second"));
    }

    /// What is below a word is where its letters are, also if those go from right to left.
    // Mutation checks: go by the order of the letters; take all of the line.
    #[test]
    fn the_letters_of_a_word_are_where_they_are_drawn() {
        use super::{Ellipsize, TextLayout, WrapMode};
        let style = ui_style("label { font-size: 20px; }");
        let mut fonts = FontDatabase::new();
        let mut of = |text: &str| {
            let (wrap, ellipsize) = (WrapMode::None, Ellipsize::None);
            TextLayout::build(text, &style, &mut fonts, None, wrap, ellipsize)
        };
        let latin = of("abcdef");
        let [first] = latin.shown_rects(0..3)[..] else {
            panic!("one part");
        };
        let [last] = latin.shown_rects(3..6)[..] else {
            panic!("one part");
        };
        assert!(first.x == 0.0 && (last.x - first.right()).abs() < 0.1);
        assert!((last.right() - latin.size().0).abs() < 0.1);
        assert_eq!(latin.shown_rects(3..3), []);
        // Each letter is two bytes.
        let hebrew = of("\u{5d0}\u{5d1}\u{5d2}\u{5d3}\u{5d4}\u{5d5}");
        let [first] = hebrew.shown_rects(0..6)[..] else {
            panic!("one part");
        };
        let [last] = hebrew.shown_rects(6..12)[..] else {
            panic!("one part");
        };
        assert!(last.x < 0.1 && (first.x - last.right()).abs() < 0.1);
        assert!((first.right() - hebrew.size().0).abs() < 0.1);
    }
}
