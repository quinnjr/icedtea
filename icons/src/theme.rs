//! The icon theme handle: which theme, where its roots are, and what it
//! inherits from.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use skia_rs_safe::codec::Image;

use super::IconFormat;
use super::chosen;
use super::drawn::{self, Icon, Listener, Look, Size};
use super::entry::AppIcon;
use super::helper::Piece;
use super::picture::Picture;
use super::render::Source;

/// The theme GTK falls back to when `settings.ini` names none.
const DEFAULT_THEME: &str = "Adwaita";

/// The spec-mandated backstop theme, where every chain terminates.
pub(crate) const HICOLOR: &str = "hicolor";

/// The most themes one chain may contain.
///
/// Adwaita's is three (`Adwaita`, `AdwaitaLegacy`, `hicolor`). The cap exists
/// because `Inherits=` is untrusted and a chain is walked on every miss.
pub(crate) const MAX_CHAIN: usize = 32;

/// The largest `Scale` a surface is ever asked for.
const MAX_SCALE: u32 = 4;

/// The most `(name, size, scale, symbolic)` lookups remembered at once.
pub(crate) const MAX_LOOKUP_CACHE: usize = 1024;

/// A lookup's cache key.
///
/// `chain` is the hash of the resolved inheritance chain. It is constant for
/// the lifetime of one `IconTheme` today, and is in the key anyway because
/// the contract puts it there and because the day a `set_theme` lands, a key
/// without it silently serves the previous theme's paths.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct LookupKey {
    chain: u64,
    name: Rc<str>,
    size: u32,
    scale: u32,
    symbolic: bool,
}

/// `true` if `name` is a usable theme directory name: non-empty, no path
/// separators, no `.`/`..`, no NUL.
///
/// The theme name comes from `settings.ini`, which is a file the user (or
/// anything running as them) writes. Joining `../../etc` onto a root would
/// walk out of it.
fn is_safe_theme_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
}

/// The most rasterised icons remembered at once.
///
/// Each entry is at most `MAX_ICON_PX²` pixels, but in practice a UI's icons
/// are 16–48 px; 256 of those is a few megabytes.
pub(crate) const MAX_RENDER_CACHE: usize = 256;

/// The output scales that any theme of this program draws for, a bit each.
static SCALES: AtomicU32 = AtomicU32::new(0);

/// Those that are no whole number, in 120ths, the latest at the end.
static FRACTIONS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// The most of them that are remembered.
const MAX_FRACTIONS: usize = 4;

/// How many pixels an icon has that is `size` on an output with `scale` 120ths.
#[must_use]
pub fn side_at(size: u32, scale: u32) -> u32 {
    let side = (u64::from(size) * u64::from(scale) + 60) / 120;
    u32::try_from(side).unwrap_or(u32::MAX).max(1)
}

/// The size at which an icon is looked for that cannot be drawn at another.
const PROBE_SIZE: u32 = 48;

/// The largest an icon of the user's theme is drawn, in pixels a side. A
/// larger one is scaled up when it is painted.
const MAX_DRAWN_PX: u32 = 1024;

/// A drawing's cache key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PictureKey {
    path: PathBuf,
    /// Which file it was then.
    stamp: Option<u64>,
    side: i32,
    /// Whether it is drawn as a symbolic icon.
    ///
    /// Part of the key, not derivable from the path: `-gtk-recolor(url(a.svg))`
    /// and a `url(a.svg)` arm of `-gtk-scaled()` name the same file at the
    /// same size and want *different* pixels.
    symbolic: bool,
}

/// A picture, and the image it makes in one palette.
type Coloured = (Picture, Rc<Image>);

/// What an [`IconTheme`] had on disk when it was asked.
pub struct IconListing {
    /// The name of every icon there is a file for.
    pub names: HashSet<Box<str>>,
    /// Every dir an icon could be added to or removed from, and the file that
    /// has the theme's name, each as it was.
    watched: Vec<(PathBuf, Option<u64>)>,
    /// How often another theme had been [chosen](crate::choose_theme), if this
    /// is of the one that is.
    chosen: Option<u64>,
}

impl IconListing {
    /// Whether icons were added or removed since, or another theme chosen.
    #[must_use]
    pub fn is_stale(&self) -> bool {
        self.is_replaced() || self.watched.iter().any(|(path, was)| stamp(path) != *was)
    }

    /// Whether another theme was [chosen](crate::choose_theme) since, which
    /// takes no look at the disk.
    pub(crate) fn is_replaced(&self) -> bool {
        self.chosen.is_some_and(|times| times != chosen::times())
    }
}

/// One icon theme, its inheritance chain, its search roots and its caches.
///
/// The user's ([`from_env`](Self::from_env)) reads no file, and never waits: it
/// has what helper processes have drawn, and tells who [asks](Self::on_change)
/// when there is more. Any other reads and draws on the spot, on the thread
/// that asks. The helper is made of one of those, and so are tests.
pub struct IconTheme {
    name: Rc<str>,
    roots: Vec<PathBuf>,
    // Read through `pixmap_dirs` below, which `lookup::find_pixmap` consumes.
    pixmaps: Vec<PathBuf>,
    /// The theme that has what this one and its parents do not.
    backstop: Option<&'static str>,
    chain: Vec<Rc<str>>,
    chain_hash: u64,
    indexes: HashMap<Rc<str>, ThemeIndex>,
    scale: u32,
    lookups: HashMap<LookupKey, IconFile>,
    /// What was drawn from the files, and the last of those as it was read.
    pictures: HashMap<PictureKey, Picture>,
    source: Option<(PathBuf, Option<u64>, Source)>,
    /// Pictures in the palettes they were asked for in, by where the
    /// picture's pixels are. It is kept with them, so no other is there.
    renders: HashMap<(usize, Option<[u32; 4]>), Coloured>,
    /// Whether this is the user's theme, which helpers draw ([`drawn`]).
    helped: bool,
    listener: Option<Arc<Listener>>,
}

impl IconTheme {
    /// Hermetic construction for tests: no environment reads at all, and no
    /// flat `/usr/share/pixmaps` fallback (see
    /// [`with_name_roots_and_pixmaps`](Self::with_name_roots_and_pixmaps)).
    #[must_use]
    pub fn with_name_and_roots(name: &str, roots: Vec<PathBuf>) -> IconTheme {
        Self::with_name_roots_and_pixmaps(name, roots, Vec::new())
    }

    /// As [`with_name_and_roots`](Self::with_name_and_roots), plus the flat,
    /// non-themed directories searched as a last resort.
    ///
    /// Split out because a flat directory is not a themed root — it has no
    /// `index.theme` and no subdirectories — and because a hermetic test must
    /// be able to exercise the fallback without reading `/usr`.
    #[must_use]
    pub fn with_name_roots_and_pixmaps(
        name: &str,
        roots: Vec<PathBuf>,
        pixmaps: Vec<PathBuf>,
    ) -> IconTheme {
        let name: Rc<str> = if is_safe_theme_name(name) {
            Rc::from(name)
        } else {
            if !name.is_empty() {
                tracing::debug!(
                    theme = name,
                    "unusable icon theme name; falling back to hicolor"
                );
            }
            Rc::from(HICOLOR)
        };
        let mut theme = IconTheme {
            name,
            roots,
            pixmaps,
            backstop: None,
            chain: Vec::new(),
            chain_hash: 0,
            indexes: HashMap::new(),
            scale: 1,
            lookups: HashMap::new(),
            pictures: HashMap::new(),
            source: None,
            renders: HashMap::new(),
            helped: false,
            listener: None,
        };
        theme.resolve_chain();
        theme
    }

    /// The active theme's directory name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The resolved inheritance chain, base theme first, `hicolor` last.
    ///
    /// `hicolor` is appended implicitly when the base theme neither is it nor
    /// names it, which is the convention every shipped theme relies on.
    /// A theme with no `index.theme` on disk still appears here — the chain
    /// is what was *declared*, and lookup simply finds nothing in it.
    #[must_use]
    pub fn chain(&self) -> &[Rc<str>] {
        &self.chain
    }

    /// The output scale icons are rasterised for, `1..=4`.
    ///
    /// Carried here rather than on `PaintCx` because contract §6 freezes
    /// `PaintCx`'s only new field as `icons` (deviation 3). The window sets
    /// it from `wl_surface.preferred_buffer_scale`.
    #[must_use]
    pub fn scale(&self) -> u32 {
        self.scale
    }

    /// Set the output scale. Zero and absurd values clamp into `1..=4`
    /// rather than producing a zero-pixel or gigapixel surface.
    pub fn set_scale(&mut self, scale: u32) {
        let clamped = scale.clamp(1, MAX_SCALE);
        SCALES.fetch_or(1 << clamped, Ordering::Relaxed);
        self.scale = clamped;
    }

    /// Set the output scale, in 120ths. For one that is no whole number, icons are asked for by
    /// [the pixels they have](side_at), at scale 1. [`Self::scale`] is the next whole one.
    pub fn set_exact_scale(&mut self, scale: u32) {
        if scale.is_multiple_of(120) {
            self.set_scale(scale / 120);
            return;
        }
        self.scale = scale.div_ceil(120).clamp(1, MAX_SCALE);
        let mut used = FRACTIONS.lock().unwrap_or_else(PoisonError::into_inner);
        if used.last() != Some(&scale) {
            used.retain(|is| *is != scale);
            used.push(scale);
            let old = used.len().saturating_sub(MAX_FRACTIONS);
            used.drain(..old);
        }
    }

    /// The themed roots, in search order.
    ///
    /// The search itself reads `self.roots` through
    /// [`candidate_paths`](Self::candidate_paths); this accessor exists for
    /// tests and diagnostics.
    #[allow(dead_code)]
    pub(crate) fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// The flat, non-themed last-resort directories.
    pub(crate) fn pixmap_dirs(&self) -> &[PathBuf] {
        &self.pixmaps
    }

    /// The parsed `index.theme` for one theme in the chain, if it has one.
    pub(crate) fn index(&self, theme: &str) -> Option<&ThemeIndex> {
        self.indexes.get(theme)
    }

    /// Read `<root>/<theme>/index.theme` from the first root that has one.
    fn read_index(&self, theme: &str) -> Option<ThemeIndex> {
        for root in &self.roots {
            let path = root.join(theme).join("index.theme");
            // An index.theme need not be valid UTF-8; a lossy read keeps the
            // ASCII keys intact, which is all the parser looks at.
            let Some(text) = super::installed::read_text(&path) else {
                continue;
            };
            return Some(ThemeIndex::parse(theme, &text));
        }
        None
    }

    /// Walk `Inherits=` breadth-first into [`chain`](Self::chain), stopping
    /// at [`MAX_CHAIN`], never revisiting a theme, and appending the backstop
    /// with its own parents, and `hicolor`.
    fn resolve_chain(&mut self) {
        self.indexes.clear();
        let mut chain: Vec<Rc<str>> = Vec::new();
        self.follow(Rc::clone(&self.name), &mut chain);
        if let Some(backstop) = self.backstop {
            self.follow(Rc::from(backstop), &mut chain);
        }
        if !chain.iter().any(|theme| &**theme == HICOLOR) && chain.len() < MAX_CHAIN {
            let hicolor: Rc<str> = Rc::from(HICOLOR);
            if let Some(index) = self.read_index(HICOLOR) {
                self.indexes.insert(Rc::clone(&hicolor), index);
            }
            chain.push(hicolor);
        }
        self.chain = chain;
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for theme in &self.chain {
            std::hash::Hash::hash(&**theme, &mut hasher);
        }
        self.chain_hash = std::hash::Hasher::finish(&hasher);
    }

    /// Add `start` to `chain`, and what it inherits from.
    fn follow(&mut self, start: Rc<str>, chain: &mut Vec<Rc<str>>) {
        let mut queue: Vec<Rc<str>> = vec![start];
        while let Some(theme) = queue.first().cloned() {
            queue.remove(0);
            if chain.len() >= MAX_CHAIN {
                tracing::debug!(
                    theme = &*self.name,
                    "icon theme inheritance chain hit its cap; the tail is ignored"
                );
                break;
            }
            if chain.iter().any(|seen| **seen == *theme) {
                continue;
            }
            chain.push(Rc::clone(&theme));
            if let Some(index) = self.read_index(&theme) {
                for parent in &index.inherits {
                    if is_safe_theme_name(parent) {
                        queue.push(Rc::clone(parent));
                    }
                }
                self.indexes.insert(Rc::clone(&theme), index);
            }
        }
    }

    /// The spec's `FindIcon`: per theme in the chain, try each `Directories`
    /// (+ `ScaledDirectories`) subdir for `name.{png,svg}` where
    /// `DirectoryMatchesSize(subdir, size, scale)`; if none matched, take that
    /// theme's minimum `DirectorySizeDistance` candidate **before** moving to
    /// the next theme; finally `/usr/share/pixmaps`.
    /// `symbolic` prefers `<name>-symbolic` and falls back to `<name>`;
    /// a total miss falls back to `image-missing`, and only then to `None`.
    ///
    /// A find is memoised on `(chain, name, size, scale, symbolic)`; a miss is
    /// not, as the icon may be installed later. The table is capped at
    /// `MAX_LOOKUP_CACHE` and emptied by [`clear_caches`](Self::clear_caches).
    pub fn lookup(
        &mut self,
        name: &str,
        size: u32,
        scale: u32,
        symbolic: bool,
    ) -> Option<IconFile> {
        self.find(name, size, scale, symbolic)
            .or_else(|| self.find(super::lookup::MISSING_ICON, size, scale, symbolic))
    }

    /// The file with the icon `name`, if there is one of its own.
    pub(crate) fn file_of(&mut self, name: &str, size: u32, scale: u32) -> Option<PathBuf> {
        self.find(name, size, scale, false).map(|file| file.path)
    }

    /// [`lookup`](Self::lookup) without the fallback.
    fn find(&mut self, name: &str, size: u32, scale: u32, symbolic: bool) -> Option<IconFile> {
        let key = LookupKey {
            chain: self.chain_hash,
            name: Rc::from(name),
            size,
            scale,
            symbolic,
        };
        if let Some(file) = self.lookups.get(&key) {
            return Some(file.clone());
        }
        let found = super::lookup::find(self, name, size, scale, symbolic)?;
        if self.lookups.len() >= MAX_LOOKUP_CACHE {
            // Whole-table eviction rather than an LRU: an icon set that
            // overflows this is one that changed wholesale (a file manager
            // scrolled to new MIME types), and the cost of rebuilding it is
            // one directory walk per icon actually on screen.
            self.lookups.clear();
        }
        self.lookups.insert(key, found.clone());
        Some(found)
    }

    /// The name of every icon this theme chain has a file for, not counting
    /// `.xpm` ones, which nothing here can draw. Whether the file is any good
    /// is not known until it is drawn ([`render_named`](Self::render_named)).
    ///
    /// For a caller with many names, or its own answer to a missing one:
    /// [`lookup`](Self::lookup) never says that it fell back to
    /// `image-missing`, and probes every directory to find out. This lists
    /// each directory once.
    #[must_use]
    pub fn listing(&mut self) -> IconListing {
        if self.helped {
            // As it is now: the user may have chosen another.
            let times = chosen::times();
            return IconEnv::from_env().listing(times);
        }
        let mut watched = self.roots.clone();
        let mut holders = Vec::new();
        for root in &self.roots {
            for theme in &self.chain {
                let home = root.join(&**theme);
                // A theme that arrives in this root changes the root.
                if !home.is_dir() {
                    continue;
                }
                watched.push(home.join("index.theme"));
                let index = self.index(theme).map_or(&[][..], |index| &index.dirs);
                for dir in index {
                    // The dirs it is in too: one that is not there yet
                    // appears in the last of them that is.
                    let mut above = Path::new(&*dir.path).ancestors().skip(1);
                    watched.extend(above.by_ref().map(|dir| home.join(dir)));
                    holders.push(home.join(&*dir.path));
                }
            }
        }
        holders.extend(self.pixmaps.iter().cloned());
        holders.sort();
        holders.dedup();
        watched.extend(holders.iter().cloned());
        watched.sort();
        watched.dedup();
        // The stamps before the names: a change in between then shows.
        let watched: Vec<_> = watched
            .into_iter()
            .map(|dir| {
                let was = stamp(&dir);
                (dir, was)
            })
            .filter(|(dir, was)| {
                was.is_some() || self.roots.contains(dir) || self.pixmaps.contains(dir)
            })
            .collect();
        let names = holders
            .iter()
            .filter_map(|dir| std::fs::read_dir(dir).ok())
            .flatten()
            .filter_map(Result::ok)
            .filter_map(|file| {
                let path = file.path();
                // As `lookup` spells them.
                let ext = path.extension()?.to_str()?;
                super::SEARCH_EXTENSIONS
                    .iter()
                    .find(|format| format.extension() == ext && **format != IconFormat::Xpm)?;
                Some(path.file_stem()?.to_str()?.into())
            })
            .collect();
        IconListing {
            names,
            watched,
            chosen: None,
        }
    }

    /// Empty every memo table.
    ///
    /// The chain and the parsed indexes are *not* caches: they are the
    /// theme's identity, and re-reading them means constructing a new
    /// `IconTheme`.
    pub fn clear_caches(&mut self) {
        self.lookups.clear();
        self.pictures.clear();
        self.source = None;
        self.renders.clear();
    }

    /// Read the themes themselves again, and forget everything found in them.
    /// Of the user's theme, every icon is looked at again when it is next used,
    /// whoever uses it.
    pub fn reload(&mut self) {
        if self.helped {
            drawn::expire();
            return;
        }
        self.resolve_chain();
        self.clear_caches();
    }

    /// How many lookups are remembered. Test observability only; nothing
    /// outside this module's tests reads it.
    #[cfg(test)]
    pub(crate) fn lookup_cache_len(&self) -> usize {
        self.lookups.len()
    }

    /// The icon to draw for `name`, in the colours of `palette` if it is
    /// symbolic. For a symbolic name that there is not it is that of a wider
    /// meaning, as with GTK (`folder-symbolic` for `folder-music-symbolic`),
    /// and `image-missing` if there is none. `None` if there is not that
    /// either, or if it is not known yet; then whoever wants to know
    /// [is told](Self::on_change).
    ///
    /// A picture of another size may come, if that is what there is: whoever
    /// paints it scales it. A palette change costs no drawing, and a repeated
    /// frame a hash probe or two. A file that will not render falls through
    /// to another size of the same icon, and then to `image-missing`, exactly
    /// as a miss does — one corrupt PNG in a theme must not paint a hole.
    pub fn render(
        &mut self,
        name: &str,
        size: u32,
        scale: u32,
        symbolic: bool,
        palette: &Palette,
    ) -> Option<Rc<Image>> {
        let mut wider = Some(name.to_string());
        while let Some(name) = wider {
            let look = self.look_named(&name, size, scale, symbolic);
            if look != Look::Nothing {
                return self.coloured(look, palette);
            }
            let parts = name.strip_suffix("-symbolic");
            let parts = parts.and_then(|name| name.rsplit_once('-'));
            wider = parts.map(|(wider, _)| format!("{wider}-symbolic"));
        }
        let look = self.look_named(super::lookup::MISSING_ICON, size, scale, symbolic);
        self.coloured(look, palette)
    }

    /// [`render`](Self::render), of the icon of this name and no other: `None` also if there is no
    /// such icon, or it cannot be drawn. It is for who has something to show in its place.
    pub fn render_own(
        &mut self,
        name: &str,
        size: u32,
        scale: u32,
        symbolic: bool,
        palette: &Palette,
    ) -> Option<Rc<Image>> {
        let look = self.look_named(name, size, scale, symbolic);
        self.coloured(look, palette)
    }

    /// Rasterise the file at `path` directly, bypassing theme lookup.
    ///
    /// `-gtk-recolor(url(...))` names a file, not an icon: there is no theme
    /// to search, but the same caches, the same recolouring and the same
    /// bounds apply.
    pub fn render_path(
        &mut self,
        path: PathBuf,
        size: u32,
        scale: u32,
        symbolic: bool,
        palette: &Palette,
    ) -> Option<Rc<Image>> {
        // The helper has another current dir.
        let path = std::path::absolute(path).ok()?;
        let look = self.look_at(path.as_os_str(), size, scale, symbolic);
        self.coloured(look, palette)
    }

    /// `look`, as an image in `palette`.
    fn coloured(&mut self, look: Look, palette: &Palette) -> Option<Rc<Image>> {
        let Look::Picture(picture) = look else {
            return None;
        };
        let key = (
            picture.bytes().as_ptr().addr(),
            picture.is_symbolic().then(|| palette.key()),
        );
        if let Some((_, image)) = self.renders.get(&key) {
            return Some(Rc::clone(image));
        }
        let image = Rc::new(picture.image(palette)?);
        if self.renders.len() >= MAX_RENDER_CACHE {
            self.renders.clear();
        }
        self.renders.insert(key, (picture, Rc::clone(&image)));
        Some(image)
    }

    /// What there is of `icon` at `size`, before it has any colours.
    pub fn look(&mut self, icon: &AppIcon, size: u32, scale: u32) -> Look {
        match icon {
            AppIcon::Named(name) => self.look_named(name, size, scale, false),
            AppIcon::Path(path) => self.look_at(path.as_os_str(), size, scale, false),
        }
    }

    fn look_named(&mut self, name: &str, size: u32, scale: u32, symbolic: bool) -> Look {
        // It would be taken for a file.
        if !super::lookup::is_safe_icon_name(name) {
            return Look::Nothing;
        }
        self.look_at(name.as_ref(), size, scale, symbolic)
    }

    /// `icon` is an absolute path or a name.
    fn look_at(&mut self, icon: &OsStr, size: u32, scale: u32, symbolic: bool) -> Look {
        if !self.helped {
            return match self.piece(icon, symbolic, size, scale, 0) {
                Piece::Picture { picture, .. } => Look::Picture(picture),
                Piece::Same | Piece::Nothing { .. } => Look::Nothing,
            };
        }
        if super::helper::installed().is_none() {
            return Look::Nothing;
        }
        let scale = scale.clamp(1, MAX_SCALE);
        let size = size.clamp(1, MAX_DRAWN_PX / scale);
        drawn::look(
            &asked(icon, symbolic),
            (size, scale),
            self.listener.as_ref(),
        )
    }

    /// Whether `icon` can be drawn: `Err` is [`Look::Soon`] or [`Look::Late`]
    /// while that is not known. If it can, it is drawn at each of `sizes`,
    /// logical pixels, for all the output scales in use.
    pub(crate) fn can_draw(&mut self, icon: &AppIcon, sizes: &[u32]) -> Result<bool, Look> {
        if !self.helped {
            return Ok(self.look(icon, PROBE_SIZE, 1) != Look::Nothing);
        }
        if super::helper::installed().is_none() {
            return Ok(false);
        }
        let fractions = FRACTIONS.lock().unwrap_or_else(PoisonError::into_inner);
        let fractions = fractions.clone();
        let mut used = SCALES.load(Ordering::Relaxed);
        if used == 0 && fractions.is_empty() {
            used = 1 << 1;
        }
        let scales = (1..=MAX_SCALE).filter(|scale| used & (1 << scale) != 0);
        let whole = scales.flat_map(|scale| sizes.iter().map(move |size| (*size, scale)));
        let exact = fractions
            .into_iter()
            .flat_map(|scale| sizes.iter().map(move |size| (side_at(*size, scale), 1)));
        let sizes: Vec<Size> = whole.chain(exact).collect();
        let icon = match icon {
            AppIcon::Named(name) => name.as_ref(),
            AppIcon::Path(path) => path.as_os_str(),
        };
        drawn::can_be_drawn(&asked(icon, false), &sizes, self.listener.as_ref())
    }

    /// Have `wake` called whenever an icon that was asked for here is another
    /// than it was, from whatever thread found out. It is for the one user of
    /// this theme, and must not block.
    pub fn on_change(&mut self, wake: impl Fn() + Send + Sync + 'static) {
        self.listener = Some(Arc::new(Listener(Box::new(wake))));
    }

    /// Draw `icon`, an absolute path or a name, from the disk and here: this is
    /// for a [`Draw`](crate::helper::Draw). `known` is the version of it there is
    /// already, or 0.
    pub fn piece(
        &mut self,
        icon: &OsStr,
        symbolic: bool,
        size: u32,
        scale: u32,
        known: u64,
    ) -> Piece {
        let mut files = Vec::new();
        if drawn::is_path(icon) {
            files.push(file_at(icon.into(), size, symbolic));
        } else if let Some(name) = icon.to_str() {
            files.extend(self.find_live(name, size, scale, symbolic));
            let other = self.find(name, PROBE_SIZE, 1, symbolic);
            files.extend(other.filter(|other| files.iter().all(|file| file.path != other.path)));
        }
        let version = version_of(&files);
        if known != 0 && version == known {
            return Piece::Same;
        }
        let side = super::render::pixel_size(size, scale);
        let drawn = files.iter().find_map(|file| self.picture(file, side));
        match drawn {
            Some(picture) => Piece::Picture { version, picture },
            None => Piece::Nothing { version },
        }
    }

    /// [`find`](Self::find), of a file that is still there.
    fn find_live(&mut self, name: &str, size: u32, scale: u32, symbolic: bool) -> Option<IconFile> {
        let file = self.find(name, size, scale, symbolic)?;
        if file.path.exists() {
            return Some(file);
        }
        // Gone since it was found: an update may have put another in its
        // place.
        self.lookups.clear();
        self.find(name, size, scale, symbolic)
    }

    /// One located file, drawn and memoised.
    fn picture(&mut self, file: &IconFile, side: i32) -> Option<Picture> {
        let stamp = stamp(&file.path);
        let key = PictureKey {
            path: file.path.clone(),
            stamp,
            side,
            symbolic: super::symbolic::is_symbolic(file),
        };
        if let Some(picture) = self.pictures.get(&key) {
            return Some(picture.clone());
        }
        // Read once for all sizes, which are asked for one after the other.
        let read =
            |source: &(PathBuf, Option<u64>, Source)| source.0 == file.path && source.1 == stamp;
        if !self.source.as_ref().is_some_and(read) {
            let source = super::render::read(&file.path, file.format)?;
            self.source = Some((file.path.clone(), stamp, source));
        }
        let (_, _, source) = self.source.as_ref()?;
        let picture = super::render::draw(source, side, key.symbolic)?;
        if self.pictures.len() >= MAX_RENDER_CACHE {
            self.pictures.clear();
        }
        self.pictures.insert(key, picture.clone());
        Some(picture)
    }

    /// How many rasterisations are remembered. Test observability only.
    #[cfg(test)]
    pub(crate) fn render_cache_len(&self) -> usize {
        self.renders.len()
    }

    /// `<root>/<theme>/<subdir>/<name>.<ext>` for every root, in order.
    ///
    /// `subdir` comes from a parsed [`ThemeIndex`], whose `Directories=`
    /// entries are already restricted to plain relative components, so the
    /// join cannot leave the root.
    pub(crate) fn candidate_paths(&self, theme: &str, subdir: &str, file: &str) -> Vec<PathBuf> {
        self.roots
            .iter()
            .map(|root| Path::new(root).join(theme).join(subdir).join(file))
            .collect()
    }
}

/// What helpers are asked for `icon` by. What its name says of it need not be
/// said twice.
fn asked(icon: &OsStr, symbolic: bool) -> Icon {
    Icon {
        icon: icon.to_owned(),
        symbolic: symbolic && !icon.as_encoded_bytes().ends_with(b"-symbolic"),
    }
}

/// The file at `path`, which no theme has been asked for.
fn file_at(path: PathBuf, size: u32, symbolic: bool) -> IconFile {
    let ext = path.extension().and_then(|ext| ext.to_str());
    IconFile {
        // It is told by what is in it.
        format: ext
            .and_then(IconFormat::from_extension)
            .unwrap_or(IconFormat::Png),
        path,
        nominal_size: size,
        scale: 1,
        symbolic,
        kind: DirKind::Fixed { size },
    }
}

/// Tells these files, as they are now, from others and from themselves at
/// another time; 0 if none is there. The same in every process of a program.
fn version_of(files: &[IconFile]) -> u64 {
    let stamps: Vec<(&Path, Option<u64>)> = files
        .iter()
        .map(|file| (&*file.path, stamp(&file.path)))
        .collect();
    if stamps.iter().all(|(_, stamp)| stamp.is_none()) {
        return 0;
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(&stamps, &mut hasher);
    std::hash::Hasher::finish(&hasher).max(1)
}

/// `gtk-icon-theme-name` from a GTK `settings.ini`, or `None`.
///
/// A hand-edited, truncated or non-UTF-8-intentioned file is untrusted
/// input: every malformed shape yields `None` and none of them panics.
/// Only the `[Settings]` section is consulted, keys are matched
/// ASCII-case-insensitively, and both key and value are trimmed.
#[must_use]
pub fn theme_name_from_settings_ini(text: &str) -> Option<String> {
    let mut in_settings = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            // An unterminated section header is malformed; treat it as
            // "not the Settings section" rather than guessing.
            in_settings = rest
                .strip_suffix(']')
                .is_some_and(|name| name.trim().eq_ignore_ascii_case("Settings"));
            continue;
        }
        if !in_settings {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if !key
            .trim()
            .trim_start_matches('\u{feff}')
            .eq_ignore_ascii_case("gtk-icon-theme-name")
        {
            continue;
        }
        let value = value.trim().trim_matches('\u{0}').trim();
        if value.is_empty() {
            continue;
        }
        return Some(value.to_owned());
    }
    None
}

/// How a subdirectory of an icon theme relates requested sizes to the icons
/// it holds: the spec's `Type` key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirKind {
    /// `Type=Fixed`: a match only at exactly `Size`.
    Fixed {
        /// The directory's declared `Size`.
        size: u32,
    },
    /// `Type=Scalable`: a match anywhere in `[MinSize, MaxSize]`.
    Scalable {
        /// `MinSize`, defaulting to `Size`.
        min: u32,
        /// `MaxSize`, defaulting to `Size`.
        max: u32,
    },
    /// `Type=Threshold` (the spec's default): a match within
    /// `Size ± Threshold`.
    Threshold {
        /// The directory's declared `Size`.
        size: u32,
        /// `Threshold`, defaulting to 2.
        threshold: u32,
    },
}

/// `a * b` in `u64`, so a hostile `Size=4294967295` in an `index.theme`
/// cannot overflow the arithmetic below.
const fn mul(a: u32, b: u32) -> u64 {
    (a as u64) * (b as u64)
}

/// `|a - b|`, saturated into a `u32`.
const fn diff(a: u64, b: u64) -> u32 {
    let d = a.abs_diff(b);
    if d > u32::MAX as u64 {
        u32::MAX
    } else {
        d as u32
    }
}

impl DirKind {
    /// The spec's `DirectoryMatchesSize`.
    ///
    /// `dir_scale` is the subdirectory's own `Scale` key; a directory only
    /// ever matches a request at its own scale, which is why a `scale=2`
    /// lookup in a theme with no `Scale=2` directories (Adwaita, as
    /// installed) matches nothing and falls to [`distance`](Self::distance).
    #[must_use]
    pub const fn matches(self, dir_scale: u32, size: u32, scale: u32) -> bool {
        if dir_scale != scale {
            return false;
        }
        match self {
            DirKind::Fixed { size: fixed } => fixed == size,
            DirKind::Scalable { min, max } => min <= size && size <= max,
            DirKind::Threshold {
                size: nominal,
                threshold,
            } => {
                nominal.saturating_sub(threshold) <= size
                    && size <= nominal.saturating_add(threshold)
            }
        }
    }

    /// The spec's `DirectorySizeDistance`, in device pixels.
    ///
    /// Zero while the request is inside the directory's range: the caller
    /// only reaches this when [`matches`](Self::matches) already failed, so a
    /// zero here means "right size, wrong scale" and still competes.
    #[must_use]
    pub const fn distance(self, dir_scale: u32, size: u32, scale: u32) -> u32 {
        let want = mul(size, scale);
        match self {
            DirKind::Fixed { size: fixed } => diff(mul(fixed, dir_scale), want),
            DirKind::Scalable { min, max } => {
                let lo = mul(min, dir_scale);
                let hi = mul(max, dir_scale);
                if want < lo {
                    diff(lo, want)
                } else if want > hi {
                    diff(want, hi)
                } else {
                    0
                }
            }
            DirKind::Threshold {
                size: nominal,
                threshold,
            } => {
                let lo = mul(nominal.saturating_sub(threshold), dir_scale);
                let hi = mul(nominal.saturating_add(threshold), dir_scale);
                if want < lo {
                    diff(lo, want)
                } else if want > hi {
                    diff(want, hi)
                } else {
                    0
                }
            }
        }
    }
}

/// The most subdirectories one theme may declare.
///
/// The stock hicolor index declares 649, with `scalable/apps`, where most
/// apps put their icon, near the end. The cap exists because `index.theme`
/// is untrusted: a file that names a million directories must cost a bounded
/// amount of work, not a bounded amount of patience.
pub(crate) const MAX_SUBDIRS: usize = 2048;

/// The most parent themes one `Inherits=` line may name.
pub(crate) const MAX_INHERITS: usize = 32;

/// The spec's default `Threshold`.
const DEFAULT_THRESHOLD: u32 = 2;

/// One subdirectory of an icon theme, as `index.theme` declares it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubDir {
    /// The path relative to the theme's own directory, e.g. `16x16/actions`.
    pub path: Rc<str>,
    /// The declared `Size`.
    pub size: u32,
    /// The declared `Scale`, defaulting to 1.
    pub scale: u32,
    /// `Type` plus the keys that type reads.
    pub kind: DirKind,
}

/// One theme's parsed `index.theme`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeIndex {
    /// The theme's directory name — **not** its localised `Name=` unless the
    /// file supplies one; lookup matches themes by directory name.
    pub name: Rc<str>,
    /// `Inherits=`, in order, with empty entries dropped.
    pub inherits: Vec<Rc<str>>,
    /// `Directories=` then `ScaledDirectories=`, in declaration order, with
    /// entries that have no group of their own dropped.
    pub dirs: Vec<SubDir>,
    /// `Hidden=`: it is a part of others, and not for anybody to choose.
    pub hidden: bool,
}

/// One `key=value` line, split on the *first* `=` and trimmed.
///
/// Localised keys (`Name[de]=`) keep their brackets here and are matched
/// exactly by the caller, so `Name[de]` never overwrites `Name`.
fn split_key_value(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line.split_once('=')?;
    Some((key.trim(), value.trim()))
}

/// A `,`-separated list, trimmed, with empty entries dropped and at most
/// `cap` entries kept.
fn comma_list(value: &str, cap: usize) -> Vec<Rc<str>> {
    value
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .take(cap)
        .map(Rc::from)
        .collect()
}

/// `true` if `path` is a usable subdirectory of a theme: relative, with
/// every component an ordinary name.
///
/// `Directories=` comes out of an `index.theme`, which is a file anything
/// running as the user may have written, and every entry is joined onto each
/// search root. `Directories=../../..` or `Directories=/etc` would otherwise
/// walk straight out of the roots the theme name is so carefully kept inside.
fn is_safe_subdir(path: &str) -> bool {
    !path.is_empty()
        && !path.contains('\0')
        && Path::new(path)
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
}

/// A `u32` key, or `default` when the value is absent, empty, negative,
/// non-numeric or larger than a `u32`.
fn u32_key(groups: &[(String, Vec<(String, String)>)], group: &str, key: &str) -> Option<u32> {
    let entries = &groups.iter().find(|(name, _)| name == group)?.1;
    let value = entries
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())?;
    value.parse::<u32>().ok()
}

impl ThemeIndex {
    /// Parse an `index.theme`.
    ///
    /// Never fails and never panics: this is a file on disk that anything at
    /// all may have written. A line that does not parse is skipped, a key
    /// that does not parse takes the spec's default, and the result is
    /// bounded by `MAX_SUBDIRS`/`MAX_INHERITS`. `name` is the theme's
    /// directory name, used when the file declares no `Name=`.
    #[must_use]
    pub fn parse(name: &str, text: &str) -> ThemeIndex {
        // Group name -> ordered key/value pairs. A duplicate key keeps the
        // first, as the desktop-entry spec says.
        let mut groups: Vec<(String, Vec<(String, String)>)> = Vec::new();
        let mut current: Option<usize> = None;

        for raw in text.lines() {
            // `\r` survives `lines()` on a CRLF file read as bytes, and a
            // lone `\r` (classic-Mac line endings, or a truncated write)
            // never splits at all -- so trim it off both ends.
            let line = raw.trim_matches(|c: char| c == '\r' || c == '\u{0}').trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(rest) = line.strip_prefix('[') {
                let Some(group) = rest.strip_suffix(']') else {
                    // An unterminated group header is not a group.
                    continue;
                };
                let group = group.trim();
                if group.is_empty() {
                    continue;
                }
                current = Some(match groups.iter().position(|(n, _)| n == group) {
                    Some(existing) => existing,
                    None => {
                        groups.push((group.to_owned(), Vec::new()));
                        groups.len() - 1
                    }
                });
                continue;
            }
            let Some(index) = current else {
                // A key before any group header belongs to nothing.
                continue;
            };
            let Some((key, value)) = split_key_value(line) else {
                continue;
            };
            if key.is_empty() {
                continue;
            }
            let entries = &mut groups[index].1;
            if !entries.iter().any(|(k, _)| k == key) {
                entries.push((key.to_owned(), value.to_owned()));
            }
        }

        let header = groups
            .iter()
            .find(|(group, _)| group == "Icon Theme")
            .map(|(_, entries)| entries.as_slice())
            .unwrap_or(&[]);
        let get = |key: &str| {
            header
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
        };

        let display_name: Rc<str> = get("Name")
            .filter(|value| !value.is_empty())
            .map_or_else(|| Rc::from(name), Rc::from);
        let inherits = get("Inherits").map_or_else(Vec::new, |v| comma_list(v, MAX_INHERITS));

        let mut declared = get("Directories").map_or_else(Vec::new, |v| comma_list(v, MAX_SUBDIRS));
        for scaled in get("ScaledDirectories").map_or_else(Vec::new, |v| comma_list(v, MAX_SUBDIRS))
        {
            if declared.len() >= MAX_SUBDIRS {
                break;
            }
            if !declared.contains(&scaled) {
                declared.push(scaled);
            }
        }

        let mut dirs = Vec::with_capacity(declared.len());
        for path in declared {
            // A traversing or absolute entry is not a subdirectory of this
            // theme, whatever the file says.
            if !is_safe_subdir(&path) {
                continue;
            }
            // A directory with no group of its own has no `Size`, and `Size`
            // is required: the spec has nothing to match it against.
            let Some(size) = u32_key(&groups, &path, "Size") else {
                continue;
            };
            let scale = u32_key(&groups, &path, "Scale")
                .filter(|scale| *scale > 0)
                .unwrap_or(1);
            let type_key = groups
                .iter()
                .find(|(group, _)| *group == *path)
                .and_then(|(_, entries)| entries.iter().find(|(k, _)| k == "Type"))
                .map(|(_, v)| v.as_str())
                .unwrap_or("Threshold");
            let kind = if type_key.eq_ignore_ascii_case("Fixed") {
                DirKind::Fixed { size }
            } else if type_key.eq_ignore_ascii_case("Scalable") {
                DirKind::Scalable {
                    min: u32_key(&groups, &path, "MinSize").unwrap_or(size),
                    max: u32_key(&groups, &path, "MaxSize").unwrap_or(size),
                }
            } else {
                DirKind::Threshold {
                    size,
                    threshold: u32_key(&groups, &path, "Threshold").unwrap_or(DEFAULT_THRESHOLD),
                }
            };
            dirs.push(SubDir {
                path,
                size,
                scale,
                kind,
            });
        }

        ThemeIndex {
            name: display_name,
            inherits,
            dirs,
            hidden: get("Hidden").is_some_and(|value| value.eq_ignore_ascii_case("true")),
        }
    }
}

/// The environment `IconTheme::from_env` reads, as data.
///
/// A struct rather than direct `std::env::var` calls so the resolution rules
/// are testable without mutating process-global state — `std::env::set_var`
/// is `unsafe` in edition 2024 and racy across the test harness's threads.
/// Same shape the toolkit's `ThemeEnv` uses for the same reason.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IconEnv {
    /// `$XDG_DATA_HOME`.
    pub xdg_data_home: Option<String>,
    /// `$XDG_DATA_DIRS`, `:`-separated.
    pub xdg_data_dirs: Option<String>,
    /// `$HOME`.
    pub home: Option<String>,
    /// `$XDG_CONFIG_HOME`.
    pub xdg_config_home: Option<String>,
    /// The theme that was [chosen](crate::choose_theme), which goes before
    /// that of GTK's file if it is installed.
    pub chosen: Option<String>,
    /// `$XCURSOR_PATH`, `:`-separated.
    pub xcursor_path: Option<String>,
}

/// Where a program looks for pointers besides the themed roots, if nobody tells it: those of
/// libXcursor, libwayland-cursor and wlroots together. `~` is what they take for the home.
const POINTER_DIRS: [&str; 7] = [
    "~/.icons",
    "/usr/share/icons",
    "/usr/share/pixmaps",
    "~/.cursors",
    "/usr/share/cursors/xorg-x11",
    "/usr/X11R6/lib/X11/icons",
    "~/.local/share/icons",
];

/// Read `name`, treating an empty value as unset — which is what
/// `XDG_DATA_DIRS=""` means.
fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

impl IconEnv {
    /// Read the variables from the process environment.
    #[must_use]
    pub fn from_env() -> IconEnv {
        IconEnv {
            xdg_data_home: env_var("XDG_DATA_HOME"),
            xdg_data_dirs: env_var("XDG_DATA_DIRS"),
            home: env_var("HOME"),
            xdg_config_home: env_var("XDG_CONFIG_HOME"),
            chosen: chosen::theme().or_else(|| env_var(chosen::VARIABLE)),
            xcursor_path: env_var("XCURSOR_PATH"),
        }
    }

    /// What `XCURSOR_PATH` has to be for every program to find the pointers that are in the
    /// [`roots`](Self::roots) as well: the one there is, or else those and [`POINTER_DIRS`].
    /// `icedtea-wait` says the same to the services.
    #[must_use]
    pub fn pointer_path(&self) -> String {
        if let Some(path) = &self.xcursor_path {
            return path.clone();
        }
        let roots = self.roots().into_iter();
        let roots = roots.filter_map(|root| root.into_os_string().into_string().ok());
        let usual = POINTER_DIRS.iter().filter_map(|dir| self.at_home(dir));
        let usual = usual.filter_map(|dir| dir.into_os_string().into_string().ok());
        let mut dirs: Vec<String> = Vec::new();
        for dir in roots.chain(usual) {
            // One with a colon in it cannot be told of.
            if !dir.contains(':') && !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
        dirs.join(":")
    }

    /// The dirs of the [`pointer_path`](Self::pointer_path).
    pub(crate) fn pointer_dirs(&self) -> Vec<PathBuf> {
        let path = self.pointer_path();
        let dirs = path.split(':').filter(|dir| !dir.is_empty());
        dirs.filter_map(|dir| self.at_home(dir)).collect()
    }

    /// `dir` with what a `~` in front stands for.
    fn at_home(&self, dir: &str) -> Option<PathBuf> {
        match dir.strip_prefix("~/") {
            Some(rest) => Some(Path::new(self.home.as_ref()?).join(rest)),
            None => Some(dir.into()),
        }
    }

    /// `$XDG_CONFIG_HOME`, falling back to `$HOME/.config`.
    #[must_use]
    pub fn config_dir(&self) -> Option<PathBuf> {
        self.xdg_config_home
            .as_ref()
            .map(PathBuf::from)
            .or_else(|| {
                self.home
                    .as_ref()
                    .map(|home| Path::new(home).join(".config"))
            })
    }

    /// GTK's settings, which name the theme.
    fn settings(&self) -> Option<PathBuf> {
        Some(self.config_dir()?.join("gtk-4.0/settings.ini"))
    }

    /// [`IconTheme::listing`] of the theme that is chosen now, which is stale
    /// once another is.
    fn listing(&self, times: u64) -> IconListing {
        // Before it is read: a change in between then shows.
        let settings = self.settings().map(|file| {
            let was = stamp(&file);
            (file, was)
        });
        let mut listing = IconTheme::from_icon_env(self).listing();
        listing.watched.extend(settings);
        listing.chosen = Some(times);
        listing
    }

    /// The themed roots, in the spec's search order:
    /// `$XDG_DATA_HOME/icons` (default `~/.local/share/icons`),
    /// `$HOME/.icons`, then each `$XDG_DATA_DIRS` entry + `/icons`
    /// (default `/usr/local/share:/usr/share`).
    #[must_use]
    pub fn roots(&self) -> Vec<PathBuf> {
        let mut roots = Vec::new();
        match (&self.xdg_data_home, &self.home) {
            (Some(data), _) => roots.push(Path::new(data).join("icons")),
            (None, Some(home)) => roots.push(Path::new(home).join(".local/share/icons")),
            (None, None) => {}
        }
        if let Some(home) = &self.home {
            roots.push(Path::new(home).join(".icons"));
        }
        let dirs = self
            .xdg_data_dirs
            .clone()
            .unwrap_or_else(|| "/usr/local/share:/usr/share".to_string());
        for dir in dirs.split(':').map(str::trim).filter(|d| !d.is_empty()) {
            roots.push(Path::new(dir).join("icons"));
        }
        roots
    }

    /// The flat, non-themed last resort.
    #[must_use]
    pub fn pixmaps(&self) -> Vec<PathBuf> {
        vec![PathBuf::from("/usr/share/pixmaps")]
    }

    /// The chosen theme, if it is installed.
    fn chosen_theme(&self) -> Option<&str> {
        let name = self.chosen.as_deref()?;
        let is_there = |root: PathBuf| root.join(name).join("index.theme").is_file();
        (is_safe_theme_name(name) && self.roots().into_iter().any(is_there)).then_some(name)
    }

    /// The chosen theme, or else `gtk-icon-theme-name` from
    /// `<config>/gtk-4.0/settings.ini`'s `[Settings]` group, or `Adwaita`.
    ///
    /// A value that is not a usable directory name is ignored rather than
    /// joined onto a root; [`IconTheme::with_name_roots_and_pixmaps`] would
    /// reject it anyway, and rejecting it here keeps the log message about
    /// the setting rather than about the theme.
    #[must_use]
    pub fn theme_name(&self) -> String {
        if let Some(name) = self.chosen_theme() {
            return name.to_string();
        }
        let Some(path) = self.settings() else {
            return DEFAULT_THEME.to_string();
        };
        let Ok(bytes) = std::fs::read(&path) else {
            return DEFAULT_THEME.to_string();
        };
        let text = String::from_utf8_lossy(&bytes);
        match theme_name_from_settings_ini(&text) {
            Some(name) if is_safe_theme_name(&name) => name,
            Some(name) => {
                tracing::debug!(
                    setting = %name,
                    path = %path.display(),
                    "gtk-icon-theme-name is not a usable theme directory name; using the default"
                );
                DEFAULT_THEME.to_string()
            }
            None => DEFAULT_THEME.to_string(),
        }
    }
}

impl IconTheme {
    /// The theme this environment selects, with the spec's roots.
    #[must_use]
    pub fn from_icon_env(env: &IconEnv) -> IconTheme {
        let mut theme =
            Self::with_name_roots_and_pixmaps(&env.theme_name(), env.roots(), env.pixmaps());
        // Many themes leave out the symbolic icons that our own programs are made of.
        if env.chosen.as_deref() == Some(theme.name()) {
            theme.backstop = Some(DEFAULT_THEME);
            theme.resolve_chain();
        }
        theme
    }

    /// The user's theme, drawn by [helpers](super::helper).
    ///
    /// That is `gtk-icon-theme-name` from
    /// `$XDG_CONFIG_HOME/gtk-4.0/settings.ini`
    /// (`[Settings]`), default `Adwaita`. Roots, in order:
    /// `$XDG_DATA_HOME/icons`, `$HOME/.icons`, each `$XDG_DATA_DIRS/icons`,
    /// then `/usr/share/pixmaps` (flat, non-themed, last resort only).
    #[must_use]
    pub fn from_env() -> IconTheme {
        IconTheme {
            helped: true,
            // The helper finds out what it is.
            ..Self::with_name_and_roots("", Vec::new())
        }
    }
}

/// One located icon file, with the geometry the directory it came from
/// declared for it.
///
/// `nominal_size`/`scale`/`kind` are the *directory's* numbers, not the
/// request's: they are what tells a renderer whether an upscale is expected
/// (a Scalable SVG) or a compromise (a Fixed PNG asked for at the wrong
/// size).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IconFile {
    /// Absolute path to the file.
    pub path: PathBuf,
    /// The format its extension names.
    pub format: IconFormat,
    /// The subdir's declared `Size`.
    pub nominal_size: u32,
    /// The subdir's declared `Scale`.
    pub scale: u32,
    /// `true` for a `-symbolic` name or a file under a `symbolic/` subdir.
    pub symbolic: bool,
    /// The subdir's `Type` and the keys it reads.
    pub kind: DirKind,
}

use crate::Rgba;
use crate::entry::stamp;

/// The vendored Adwaita `@success_color` (`themes/adwaita-light.css:1920`).
const DEFAULT_SUCCESS: Rgba = Rgba {
    r: 0x33 as f32 / 255.0,
    g: 0xd1 as f32 / 255.0,
    b: 0x7a as f32 / 255.0,
    a: 1.0,
};
/// The vendored Adwaita `@warning_color` (`themes/adwaita-light.css:1918`).
const DEFAULT_WARNING: Rgba = Rgba {
    r: 0xf5 as f32 / 255.0,
    g: 0x79 as f32 / 255.0,
    b: 0x00 as f32 / 255.0,
    a: 1.0,
};
/// The vendored Adwaita `@error_color` (`themes/adwaita-light.css:1919`).
const DEFAULT_ERROR: Rgba = Rgba {
    r: 0xcc as f32 / 255.0,
    g: 0x00 as f32 / 255.0,
    b: 0x00 as f32 / 255.0,
    a: 1.0,
};

/// The four logical slots GTK passes positionally as
/// `[foreground, success, warning, error]`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Palette {
    /// `colors[0]`: the icon's foreground, i.e. the painting node's `color`.
    pub foreground: Rgba,
    /// `colors[1]`.
    pub success: Rgba,
    /// `colors[2]`.
    pub warning: Rgba,
    /// `colors[3]`.
    pub error: Rgba,
}

impl Palette {
    /// A palette with `foreground` and the theme's default status colours.
    ///
    /// The three defaults are the vendored Adwaita sheet's own
    /// `@success_color`/`@warning_color`/`@error_color`, so an icon rendered
    /// without a sheet in hand matches one rendered with it.
    #[must_use]
    pub const fn for_color(foreground: Rgba) -> Palette {
        Palette {
            foreground,
            success: DEFAULT_SUCCESS,
            warning: DEFAULT_WARNING,
            error: DEFAULT_ERROR,
        }
    }

    /// The four slots packed as `0xAARRGGBB`, for use as a cache key.
    ///
    /// `Palette` holds `f32`s and so is neither `Eq` nor `Hash`; the packed
    /// form is exactly what a rasterisation depends on, since that is what
    /// reaches the SVG's `fill`.
    #[must_use]
    pub fn key(self) -> [u32; 4] {
        [
            self.foreground.to_color32().0,
            self.success.to_color32().0,
            self.warning.to_color32().0,
            self.error.to_color32().0,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hermetic_theme_appends_hicolor_to_its_chain() {
        let theme = IconTheme::with_name_and_roots("Adwaita", vec![]);
        assert_eq!(theme.name(), "Adwaita");
        assert_eq!(
            theme.chain().iter().map(|s| &**s).collect::<Vec<_>>(),
            vec!["Adwaita", "hicolor"]
        );
        assert!(theme.roots().is_empty());
    }

    #[test]
    fn hicolor_is_never_appended_twice() {
        let theme = IconTheme::with_name_and_roots("hicolor", vec![]);
        assert_eq!(
            theme.chain().iter().map(|s| &**s).collect::<Vec<_>>(),
            vec!["hicolor"]
        );
    }

    // Reconciliation (Task 4): P4's `is_safe_theme_name` predecessor trimmed
    // and treated an all-whitespace name as blank, defaulting to Adwaita.
    // Task 4's `is_safe_theme_name` does not trim -- it only rejects empty,
    // `.`/`..`, separators and NUL -- so three spaces is a literal (if
    // useless) theme name that simply matches nothing on disk. Updated to
    // assert the new, spec-driven behaviour rather than the old default.
    #[test]
    fn a_whitespace_theme_name_is_taken_literally_and_matches_nothing() {
        let theme = IconTheme::with_name_and_roots("   ", vec![]);
        assert_eq!(theme.name(), "   ");
        assert_eq!(
            theme.chain().iter().map(|s| &**s).collect::<Vec<_>>(),
            vec!["   ", "hicolor"]
        );
    }

    #[test]
    fn settings_ini_is_read_only_from_the_settings_section() {
        let ini = "[Other]\ngtk-icon-theme-name=Wrong\n\
                   [Settings]\ngtk-theme-name = Adwaita\n\
                   gtk-icon-theme-name = Papirus \n";
        assert_eq!(
            theme_name_from_settings_ini(ini).as_deref(),
            Some("Papirus")
        );
    }

    #[test]
    fn a_malformed_settings_ini_never_panics_and_yields_nothing() {
        // Untrusted input (contract "cross-cutting rules"): every one of
        // these is a real shape a hand-edited settings.ini can take.
        for text in [
            "",
            "\u{0}\u{1}\u{2}",
            "[Settings",
            "[Settings]\n=",
            "[Settings]\ngtk-icon-theme-name",
            "[Settings]\ngtk-icon-theme-name=",
            "[Settings]\ngtk-icon-theme-name=   ",
            "[Settings]\n=Papirus",
            "gtk-icon-theme-name=NoSection",
            "[Settings]\n\u{feff}gtk-icon-theme-name=Ok\u{0}",
            "[Settings]\ngtk-icon-theme-name=日本語のテーマ",
            &"[".repeat(10_000),
            &format!("[Settings]\ngtk-icon-theme-name={}", "x".repeat(100_000)),
        ] {
            let got = theme_name_from_settings_ini(text);
            match text {
                t if t.contains("=Ok") => assert_eq!(got.as_deref(), Some("Ok")),
                t if t.contains("日本語") => assert_eq!(got.as_deref(), Some("日本語のテーマ")),
                t if t.contains(&"x".repeat(64)) => assert_eq!(got.map(|s| s.len()), Some(100_000)),
                _ => assert_eq!(got, None, "unexpected name from {text:?}"),
            }
        }
    }

    #[test]
    fn clear_caches_keeps_the_identity_of_the_theme() {
        let mut theme =
            IconTheme::with_name_and_roots("Papirus", vec![std::path::PathBuf::from("/tmp/icons")]);
        theme.clear_caches();
        assert_eq!(theme.name(), "Papirus");
        assert_eq!(theme.roots().len(), 1);
    }

    use super::{MAX_INHERITS, MAX_SUBDIRS, ThemeIndex};

    const MINI: &str = "\
[Icon Theme]
Name=MiniTheme
Comment=A hermetic fixture
Inherits=MiniParent
Directories=16x16/actions,scalable/actions
ScaledDirectories=16x16@2/actions

[16x16/actions]
Size=16
Type=Fixed
Context=Actions

[scalable/actions]
Size=128
MinSize=8
MaxSize=512
Type=Scalable

[16x16@2/actions]
Size=16
Scale=2
Type=Fixed
";

    // Mutation check: stop appending `ScaledDirectories` to `dirs` and the
    // `16x16@2/actions` assertions fail -- which is the whole HiDPI path for
    // a theme that ships pre-rendered 2x assets.
    #[test]
    fn an_index_theme_parses_its_directories_inherits_and_types() {
        let index = ThemeIndex::parse("MiniTheme", MINI);
        assert_eq!(&*index.name, "MiniTheme");
        assert_eq!(index.inherits.len(), 1);
        assert_eq!(&*index.inherits[0], "MiniParent");
        assert_eq!(index.dirs.len(), 3);

        assert_eq!(&*index.dirs[0].path, "16x16/actions");
        assert_eq!(index.dirs[0].size, 16);
        assert_eq!(index.dirs[0].scale, 1);
        assert_eq!(index.dirs[0].kind, DirKind::Fixed { size: 16 });

        assert_eq!(&*index.dirs[1].path, "scalable/actions");
        assert_eq!(index.dirs[1].kind, DirKind::Scalable { min: 8, max: 512 });

        assert_eq!(&*index.dirs[2].path, "16x16@2/actions");
        assert_eq!(index.dirs[2].scale, 2);
    }

    // `Type` defaults to Threshold and `Threshold` to 2; `MinSize`/`MaxSize`
    // default to `Size`; `Scale` defaults to 1. All four are spec defaults
    // and all four are load-bearing for real themes.
    // Mutation check: default `Threshold` to 0 and the `matches(1, 22, 1)`
    // assertion fails.
    #[test]
    fn omitted_keys_take_the_specs_defaults() {
        let text = "\
[Icon Theme]
Directories=a,b
[a]
Size=24
[b]
Size=48
Type=Scalable
";
        let index = ThemeIndex::parse("T", text);
        assert_eq!(
            index.dirs[0].kind,
            DirKind::Threshold {
                size: 24,
                threshold: 2
            }
        );
        assert!(index.dirs[0].kind.matches(1, 22, 1));
        assert_eq!(index.dirs[0].scale, 1);
        assert_eq!(index.dirs[1].kind, DirKind::Scalable { min: 48, max: 48 });
    }

    // A directory named in `Directories=` with no group of its own is not a
    // directory: the spec requires `Size`, and GTK skips such entries rather
    // than inventing one.
    // Mutation check: emit a `SubDir` for a group-less name and `dirs.len()`
    // becomes 2.
    #[test]
    fn a_directory_without_a_group_is_dropped() {
        let text = "\
[Icon Theme]
Directories=ghost,real
[real]
Size=16
Type=Fixed
";
        let index = ThemeIndex::parse("T", text);
        assert_eq!(index.dirs.len(), 1);
        assert_eq!(&*index.dirs[0].path, "real");
    }

    // `Directories=` is untrusted, and every entry is joined onto each search
    // root: an entry that is absolute or that climbs out of the theme is not
    // a subdirectory of it and is dropped.
    // Mutation check: drop `is_safe_subdir` and `dirs.len()` becomes 4, with
    // `candidate_paths` then producing `/etc/passwd.png` and
    // `<root>/../../evil/x.png`.
    #[test]
    fn a_traversing_or_absolute_directory_entry_is_dropped() {
        let text = "\
[Icon Theme]
Directories=../../evil,/etc,./here,ok/actions
[../../evil]
Size=16
[/etc]
Size=16
[./here]
Size=16
[ok/actions]
Size=16
";
        let index = ThemeIndex::parse("T", text);
        let paths: Vec<&str> = index.dirs.iter().map(|d| &*d.path).collect();
        assert_eq!(paths, vec!["ok/actions"]);

        let theme = IconTheme::with_name_and_roots("T", vec![PathBuf::from("/roots")]);
        for hostile in ["../../evil", "/etc", ".", "..", "a/../../b"] {
            assert!(
                !is_safe_subdir(hostile),
                "{hostile:?} was accepted as a subdirectory"
            );
        }
        assert!(is_safe_subdir("16x16/actions"));
        assert_eq!(
            theme.candidate_paths("T", "16x16/actions", "a.png"),
            vec![PathBuf::from("/roots/T/16x16/actions/a.png")]
        );
    }

    // Comments, blank lines, CRLF line endings, whitespace around `=`, and
    // the localised `Name[de]=` form all appear in shipped index.theme files.
    // Mutation check: split on `'='` with `split('=')` and take the last
    // field, and the `Comment` line's second `=` corrupts nothing here but
    // the `Inherits` assertion fails once a value contains one.
    #[test]
    fn comments_crlf_and_localised_keys_are_tolerated() {
        let text = "# a comment\r\n\
                    [Icon Theme]\r\n\
                    Name[de]=Mini\r\n\
                    Name = MiniTheme \r\n\
                    Inherits = a , b ,, c \r\n\
                    Directories=d\r\n\
                    \r\n\
                    [d]\r\n\
                    Size=16\r\n";
        let index = ThemeIndex::parse("fallback", text);
        assert_eq!(&*index.name, "MiniTheme");
        let inherits: Vec<&str> = index.inherits.iter().map(|s| &**s).collect();
        assert_eq!(inherits, vec!["a", "b", "c"]);
        assert_eq!(index.dirs.len(), 1);
    }

    // Mutation check: put the cap back to 512 and `scalable/apps` is gone.
    #[test]
    fn an_index_as_long_as_the_stock_hicolor_is_read_to_its_end() {
        let dirs: String = (0..648).map(|i| format!("d{i},")).collect();
        let groups: String = (0..648).map(|i| format!("[d{i}]\nSize=16\n")).collect();
        let text = format!(
            "[Icon Theme]\nName=Hicolor\nDirectories={dirs}scalable/apps\n\
             {groups}[scalable/apps]\nSize=128\nType=Scalable\n"
        );
        let index = ThemeIndex::parse("hicolor", &text);
        assert!(index.dirs.iter().any(|dir| &*dir.path == "scalable/apps"));
    }

    // Untrusted input: nothing below may panic, and every bound holds.
    // Mutation check: remove the MAX_SUBDIRS truncation and the
    // `dirs.len() <= MAX_SUBDIRS` assertion fails on the flood input.
    #[test]
    fn a_hostile_index_theme_never_panics_and_stays_bounded() {
        let flood_dirs: String = (0..MAX_SUBDIRS * 3)
            .map(|i| format!("d{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let mut flood = format!("[Icon Theme]\nDirectories={flood_dirs}\n");
        for i in 0..MAX_SUBDIRS * 3 {
            flood.push_str(&format!("[d{i}]\nSize=16\n"));
        }
        let index = ThemeIndex::parse("T", &flood);
        assert!(index.dirs.len() <= MAX_SUBDIRS);

        let many_inherits: String = (0..MAX_INHERITS * 4)
            .map(|i| format!("p{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let index = ThemeIndex::parse("T", &format!("[Icon Theme]\nInherits={many_inherits}\n"));
        assert!(index.inherits.len() <= MAX_INHERITS);

        for hostile in [
            "",
            "\0\0\0",
            "[",
            "[]",
            "[Icon Theme",
            "=",
            "Size=16",
            "[a]\nSize=\n",
            "[a]\nSize=-1\n",
            "[a]\nSize=99999999999999999999\n",
            "[Icon Theme]\nDirectories=,,,,\n",
            "[Icon Theme]\nInherits=\n",
            "[Icon Theme]\nDirectories=a\n[a]\nSize=4294967295\nType=Scalable\nMinSize=4294967295\nMaxSize=0\n",
            "[Icon Theme]\r\rDirectories=a\r[a]\rSize=16",
        ] {
            let index = ThemeIndex::parse("T", hostile);
            assert!(index.dirs.len() <= MAX_SUBDIRS, "input: {hostile:?}");
            assert!(index.inherits.len() <= MAX_INHERITS, "input: {hostile:?}");
        }

        // Pseudo-random bytes, deterministically generated: an index.theme
        // can be any file at all that happens to sit at that path.
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        for _ in 0..256 {
            let mut bytes = Vec::with_capacity(512);
            for _ in 0..512 {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                bytes.push((state & 0xFF) as u8);
            }
            let text = String::from_utf8_lossy(&bytes);
            let index = ThemeIndex::parse("T", &text);
            assert!(index.dirs.len() <= MAX_SUBDIRS);
        }
    }

    use super::{HICOLOR, IconTheme};
    use crate::test_support::{pixmaps, roots};

    // The spec's chain: the base theme, then everything it Inherits
    // transitively, then hicolor -- which is appended implicitly because a
    // theme that is not hicolor and does not name it still has to terminate
    // there.
    // Mutation check: stop appending hicolor and the last assertion fails,
    // taking `image-missing` (which only hicolor has) with it.
    #[test]
    fn the_chain_is_the_theme_its_parents_and_then_hicolor() {
        let theme = IconTheme::with_name_and_roots("MiniTheme", roots());
        let chain: Vec<&str> = theme.chain().iter().map(|s| &**s).collect();
        assert_eq!(chain, vec!["MiniTheme", "MiniParent", HICOLOR]);
        assert_eq!(theme.name(), "MiniTheme");
    }

    // hicolor is not appended to itself.
    // Mutation check: drop the `name != HICOLOR` guard and the chain becomes
    // ["hicolor", "hicolor"].
    #[test]
    fn hicolor_does_not_inherit_from_itself() {
        let theme = IconTheme::with_name_and_roots(HICOLOR, roots());
        let chain: Vec<&str> = theme.chain().iter().map(|s| &**s).collect();
        assert_eq!(chain, vec![HICOLOR]);
    }

    // A cycle in Inherits= is a file on disk saying so; it must terminate.
    // Mutation check: remove the `seen` set and this test hangs (which the
    // harness reports as a timeout, not a failure -- so run it alone if it
    // ever regresses).
    #[test]
    fn an_inheritance_cycle_terminates() {
        let theme = IconTheme::with_name_and_roots("MiniLoopA", roots());
        let chain: Vec<&str> = theme.chain().iter().map(|s| &**s).collect();
        assert_eq!(chain, vec!["MiniLoopA", "MiniLoopB", HICOLOR]);
    }

    // A theme name that resolves to nothing on disk still produces a usable
    // theme: the chain terminates at hicolor and every lookup misses.
    // Mutation check: `unwrap()` the missing index and this panics.
    #[test]
    fn a_missing_theme_still_yields_a_terminating_chain() {
        let theme = IconTheme::with_name_and_roots("NoSuchTheme", roots());
        let chain: Vec<&str> = theme.chain().iter().map(|s| &**s).collect();
        assert_eq!(chain, vec!["NoSuchTheme", HICOLOR]);
        assert!(theme.index("NoSuchTheme").is_none());
        assert!(theme.index("MiniParent").is_none());
        assert!(theme.index(HICOLOR).is_some());
    }

    // An empty name is not a theme; GTK's own default is Adwaita and the
    // spec's backstop is hicolor, and with nothing to go on hicolor is the
    // honest answer.
    // Mutation check: keep the empty name in the chain and the assertion
    // finds a leading "".
    #[test]
    fn an_empty_theme_name_falls_back_to_hicolor() {
        let theme = IconTheme::with_name_and_roots("", roots());
        assert_eq!(theme.name(), HICOLOR);
        let chain: Vec<&str> = theme.chain().iter().map(|s| &**s).collect();
        assert_eq!(chain, vec![HICOLOR]);
    }

    // A theme name is untrusted (it comes from settings.ini): it must not be
    // able to escape the roots.
    // Mutation check: drop the separator/`..` rejection and the chain
    // contains the traversal name, which then joins into a path outside the
    // root.
    #[test]
    fn a_traversing_theme_name_is_refused() {
        for hostile in ["../../etc", "a/b", "..", ".", "a\0b"] {
            let theme = IconTheme::with_name_and_roots(hostile, roots());
            assert_eq!(
                theme.name(),
                HICOLOR,
                "{hostile:?} was accepted as a theme name"
            );
        }
    }

    // The chain is bounded even against a pathological on-disk theme graph.
    // Mutation check: remove the MAX_CHAIN cap; this still passes on the
    // fixture, which is why the bound is also asserted directly.
    #[test]
    fn the_chain_is_bounded() {
        let theme = IconTheme::with_name_and_roots("MiniTheme", roots());
        assert!(theme.chain().len() <= super::MAX_CHAIN);
    }

    // The output scale is carried here because `PaintCx` gains exactly one
    // field and `ResolveEnv` has no scale (deviation 3).
    // Mutation check: drop the clamp and `set_scale(0)` makes every render
    // ask for a zero-pixel surface.
    #[test]
    fn the_output_scale_is_clamped_to_a_sane_range() {
        let mut theme = IconTheme::with_name_and_roots("MiniTheme", roots());
        assert_eq!(theme.scale(), 1);
        theme.set_scale(2);
        assert_eq!(theme.scale(), 2);
        theme.set_scale(0);
        assert_eq!(theme.scale(), 1);
        theme.set_scale(u32::MAX);
        assert_eq!(theme.scale(), 4);
    }

    // `with_name_and_roots` is the hermetic constructor: it reads no
    // environment and, per deviation 4, no /usr/share/pixmaps either.
    // Mutation check: have it fill `pixmaps` with the system path and the
    // first assertion fails.
    #[test]
    fn the_hermetic_constructor_has_no_flat_fallback_and_the_other_one_does() {
        let hermetic = IconTheme::with_name_and_roots("MiniTheme", roots());
        assert!(hermetic.pixmap_dirs().is_empty());
        let with_flat = IconTheme::with_name_roots_and_pixmaps("MiniTheme", roots(), pixmaps());
        assert_eq!(with_flat.pixmap_dirs(), pixmaps().as_slice());
        assert_eq!(with_flat.roots(), roots().as_slice());
        let _: &[PathBuf] = hermetic.roots();
    }

    use super::IconEnv;

    // The spec's root order: $XDG_DATA_HOME/icons, $HOME/.icons, then each
    // $XDG_DATA_DIRS entry + /icons. `/usr/share/pixmaps` is not a root: it
    // is the flat last resort, and it comes back from `pixmaps()`.
    // Mutation check: move `$HOME/.icons` ahead of `$XDG_DATA_HOME/icons`
    // and the vector comparison fails.
    #[test]
    fn the_search_roots_are_the_specs_in_the_specs_order() {
        let env = IconEnv {
            xdg_data_home: Some("/data".to_string()),
            xdg_data_dirs: Some("/one:/two".to_string()),
            home: Some("/home/u".to_string()),
            xdg_config_home: None,
            chosen: None,
            xcursor_path: None,
        };
        assert_eq!(
            env.roots(),
            vec![
                PathBuf::from("/data/icons"),
                PathBuf::from("/home/u/.icons"),
                PathBuf::from("/one/icons"),
                PathBuf::from("/two/icons"),
            ]
        );
        assert_eq!(env.pixmaps(), vec![PathBuf::from("/usr/share/pixmaps")]);
    }

    // Unset variables take the XDG defaults: $HOME/.local/share for
    // XDG_DATA_HOME, /usr/local/share:/usr/share for XDG_DATA_DIRS.
    // Mutation check: drop the XDG_DATA_DIRS default and the last two
    // entries disappear -- taking /usr/share/icons, i.e. every installed
    // theme, with them.
    #[test]
    fn unset_variables_take_the_xdg_defaults() {
        let env = IconEnv {
            xdg_data_home: None,
            xdg_data_dirs: None,
            home: Some("/home/u".to_string()),
            xdg_config_home: None,
            chosen: None,
            xcursor_path: None,
        };
        assert_eq!(
            env.roots(),
            vec![
                PathBuf::from("/home/u/.local/share/icons"),
                PathBuf::from("/home/u/.icons"),
                PathBuf::from("/usr/local/share/icons"),
                PathBuf::from("/usr/share/icons"),
            ]
        );
    }

    // With no $HOME at all there is still a usable system search path.
    // Mutation check: `unwrap()` the home and this panics.
    #[test]
    fn an_environment_with_nothing_set_still_searches_the_system_dirs() {
        let env = IconEnv::default();
        assert_eq!(
            env.roots(),
            vec![
                PathBuf::from("/usr/local/share/icons"),
                PathBuf::from("/usr/share/icons"),
            ]
        );
        assert_eq!(env.theme_name(), "Adwaita");
    }

    // GTK reads gtk-icon-theme-name from the [Settings] group of
    // $XDG_CONFIG_HOME/gtk-4.0/settings.ini, and defaults to Adwaita.
    // Mutation check: read the key from any group and the "wrong group"
    // case returns Papirus.
    #[test]
    fn the_theme_name_comes_from_gtk_fours_settings_ini() {
        let dir = tempfile::tempdir().expect("tempdir");
        let gtk4 = dir.path().join("gtk-4.0");
        std::fs::create_dir_all(&gtk4).expect("mkdir");
        std::fs::write(
            gtk4.join("settings.ini"),
            "# generated\n[Settings]\ngtk-theme-name=Adwaita\ngtk-icon-theme-name = Papirus \n",
        )
        .expect("write");
        let env = IconEnv {
            xdg_config_home: Some(dir.path().display().to_string()),
            ..IconEnv::default()
        };
        assert_eq!(env.theme_name(), "Papirus");

        std::fs::write(
            gtk4.join("settings.ini"),
            "[Other]\ngtk-icon-theme-name=Papirus\n",
        )
        .expect("write");
        assert_eq!(env.theme_name(), "Adwaita");
    }

    /// The chosen theme goes before that of GTK's file, for as long as it is installed. What it
    /// lacks is Adwaita's.
    // Mutation checks: go by the file first; choose what is not there, or what has a slash in
    // its name; leave out the backstop, or have it for any theme.
    #[test]
    fn the_chosen_theme_is_that_of_our_settings() {
        let dir = tempfile::tempdir().expect("tempdir");
        let at = |path: &str| dir.path().join(path);
        for name in ["Chosen", "OfFile", "Adwaita"] {
            let theme = at("icons").join(name);
            std::fs::create_dir_all(theme.join("a")).expect("mkdir");
            let index = "[Icon Theme]\nDirectories=a\n[a]\nSize=16\n";
            std::fs::write(theme.join("index.theme"), index).expect("write");
        }
        std::fs::write(at("icons/Adwaita/a/own-symbolic.svg"), "").expect("write");
        std::fs::write(at("index.theme"), "").expect("write");
        std::fs::create_dir_all(at("gtk-4.0")).expect("mkdir");
        let settings = "[Settings]\ngtk-icon-theme-name=OfFile\n";
        std::fs::write(at("gtk-4.0/settings.ini"), settings).expect("write");
        let of = |chosen: Option<&str>| {
            IconTheme::from_icon_env(&IconEnv {
                xdg_config_home: Some(dir.path().display().to_string()),
                xdg_data_dirs: Some(dir.path().display().to_string()),
                chosen: chosen.map(str::to_owned),
                ..IconEnv::default()
            })
        };
        for (chosen, name, has_own) in [
            (Some("Chosen"), "Chosen", true),
            (Some("Gone"), "OfFile", false),
            (Some(".."), "OfFile", false),
            (None, "OfFile", false),
        ] {
            let mut theme = of(chosen);
            assert_eq!(theme.name(), name, "{chosen:?}");
            let own = theme.file_of("own-symbolic", 16, 1);
            assert_eq!(own.is_some(), has_own, "{chosen:?}");
        }
    }

    // Mutation check: do not watch the file, or only one that is there.
    #[test]
    fn another_theme_makes_a_listing_stale() {
        let dir = tempfile::tempdir().expect("tempdir");
        let gtk4 = dir.path().join("gtk-4.0");
        std::fs::create_dir_all(&gtk4).expect("mkdir");
        let env = IconEnv {
            xdg_config_home: Some(dir.path().display().to_string()),
            xdg_data_dirs: Some(dir.path().display().to_string()),
            ..IconEnv::default()
        };
        let mut listing = env.listing(chosen::times());
        for theme in ["One", "Other"] {
            assert!(!listing.is_stale(), "before {theme}");
            let text = format!("[Settings]\ngtk-icon-theme-name={theme}\n");
            std::fs::write(gtk4.join("settings.ini"), text).expect("write");
            assert!(listing.is_stale(), "{theme}");
            listing = env.listing(chosen::times());
        }
    }

    // Mutation check: tell the files by their paths and times.
    #[test]
    fn a_file_in_the_place_of_another_has_another_version() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("a.svg");
        let version = || version_of(&[file_at(path.clone(), 16, false)]);
        let write = |text: &str| {
            let new = dir.path().join("new");
            std::fs::write(&new, text).expect("write");
            let file = std::fs::File::options().write(true).open(&new);
            let then = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1);
            file.and_then(|file| file.set_modified(then))
                .expect("a time");
            std::fs::rename(&new, &path).expect("moved");
        };
        assert_eq!(version(), 0);
        write("one");
        let one = version();
        assert_eq!(version(), one);
        write("two");
        assert!(![0, one].contains(&version()));
    }

    // settings.ini is untrusted, and so is the value in it.
    // Mutation check: stop validating the name and the traversal case comes
    // back as "../../etc" instead of Adwaita.
    #[test]
    fn a_hostile_settings_ini_never_panics_and_never_escapes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let gtk4 = dir.path().join("gtk-4.0");
        std::fs::create_dir_all(&gtk4).expect("mkdir");
        let env = IconEnv {
            xdg_config_home: Some(dir.path().display().to_string()),
            ..IconEnv::default()
        };
        for (text, expected) in [
            ("", "Adwaita"),
            ("[Settings]", "Adwaita"),
            ("[Settings]\ngtk-icon-theme-name=\n", "Adwaita"),
            ("[Settings]\ngtk-icon-theme-name=../../etc\n", "Adwaita"),
            ("[Settings]\ngtk-icon-theme-name=a/b\n", "Adwaita"),
            ("[Settings]\ngtk-icon-theme-name=Papirus\n", "Papirus"),
            ("\0\0\0[Settings]\0", "Adwaita"),
            ("[Settings]\r\ngtk-icon-theme-name=Papirus\r\n", "Papirus"),
        ] {
            std::fs::write(gtk4.join("settings.ini"), text).expect("write");
            let theme = IconTheme::from_icon_env(&env);
            assert_eq!(theme.name(), expected, "settings.ini: {text:?}");
        }
    }

    // The one settings.ini reader is the one `IconEnv::theme_name` calls,
    // and it keeps a value's quotes, as GTK's own key-file reader does for an
    // unquoted-string key.
    // Mutation check: trim quotes as well and the quoted case comes back
    // without them, which GTK does not do; read the key from any group and
    // the `[Other]` case returns Wrong.
    #[test]
    fn the_ini_reader_finds_the_key_in_its_own_group_only() {
        assert_eq!(
            theme_name_from_settings_ini("[Other]\ngtk-icon-theme-name=Wrong\n"),
            None
        );
        assert_eq!(
            theme_name_from_settings_ini("[Settings]\ngtk-icon-theme-name=\"q\"\n").as_deref(),
            Some("\"q\"")
        );
        assert_eq!(
            theme_name_from_settings_ini("[Settings]\ngtk-theme-name=Adwaita\n"),
            None
        );
        assert_eq!(theme_name_from_settings_ini(""), None);
    }

    // A cache is only a cache if a second call does not touch the disk. The
    // proof: look up, delete the file, look up again -- and still get it.
    // Mutation check: bypass the memo table in `lookup` and the second
    // assertion returns image-missing instead of the deleted file.
    #[test]
    fn a_second_lookup_does_not_touch_the_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("root");
        let actions = root.join("T/16x16/actions");
        std::fs::create_dir_all(&actions).expect("mkdir");
        std::fs::write(
            root.join("T/index.theme"),
            "[Icon Theme]\nDirectories=16x16/actions\n[16x16/actions]\nSize=16\nType=Fixed\n",
        )
        .expect("write");
        let icon = actions.join("a.png");
        std::fs::write(&icon, b"not really a png, lookup never decodes").expect("write");

        let mut theme = IconTheme::with_name_and_roots("T", vec![root]);
        let first = theme.lookup("a", 16, 1, false).expect("found");
        assert_eq!(first.path, icon);

        std::fs::remove_file(&icon).expect("remove");
        let second = theme.lookup("a", 16, 1, false).expect("cached");
        assert_eq!(second.path, icon);

        theme.clear_caches();
        assert!(theme.lookup("a", 16, 1, false).is_none());
    }

    // Every part of the key separates entries -- a size, a scale and the
    // symbolic flag all produce different files.
    // Mutation check: drop `symbolic` from the key and the fourth
    // assertion returns the PNG.
    #[test]
    fn the_cache_key_separates_size_scale_and_symbolic() {
        let mut theme = IconTheme::with_name_and_roots("MiniTheme", roots());
        let png = theme.lookup("document-open", 16, 1, false).expect("found");
        let svg = theme.lookup("document-open", 128, 1, false).expect("found");
        let sym = theme.lookup("document-open", 16, 1, true).expect("found");
        assert_ne!(png.path, svg.path);
        assert_ne!(png.path, sym.path);
        assert!(sym.symbolic);
        assert_eq!(theme.lookup_cache_len(), 3);
    }

    // The cache is bounded: an application that generates icon names (a
    // file manager showing MIME icons, say) must not grow it forever.
    // Mutation check: remove the eviction and the assertion fails.
    #[test]
    fn the_lookup_cache_is_bounded() {
        let mut theme = IconTheme::with_name_and_roots("MiniTheme", roots());
        for size in 0..super::MAX_LOOKUP_CACHE * 2 {
            let _ = theme.lookup("document-open", size as u32, 1, false);
        }
        assert!(theme.lookup_cache_len() <= super::MAX_LOOKUP_CACHE);
    }

    // Mutation check: key on the foreground alone and the last assertion
    // fails, so a palette change would serve a stale rasterisation.
    #[test]
    fn the_palette_key_separates_every_slot() {
        let base = Palette::for_color(Rgba {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        });
        let other = Palette {
            success: Rgba {
                r: 1.0,
                g: 0.0,
                b: 0.0,
                a: 1.0,
            },
            ..base
        };
        assert_eq!(base.key(), base.key());
        assert_ne!(base.key(), other.key());
    }

    // The paint path: a name in, pixels out.
    // Mutation check: pass `symbolic: false` through to `lookup` regardless
    // and the second assertion's colour becomes the full-colour blue.
    #[test]
    fn render_resolves_a_name_all_the_way_to_pixels() {
        let mut theme = IconTheme::with_name_and_roots("MiniTheme", roots());
        let palette = Palette {
            foreground: Rgba {
                r: 0x35 as f32 / 255.0,
                g: 0x84 as f32 / 255.0,
                b: 0xe4 as f32 / 255.0,
                a: 1.0,
            },
            ..Palette::for_color(Rgba::TRANSPARENT)
        };
        let image = theme
            .render("document-open", 16, 1, false, &palette)
            .expect("rendered");
        assert_eq!(image.width(), 16);

        let symbolic = theme
            .render("document-open", 16, 1, true, &palette)
            .expect("rendered");
        assert_eq!(symbolic.width(), 16);
        assert!(!Rc::ptr_eq(&image, &symbolic));
    }

    // Mutation check: go straight to `image-missing`, or to the wider name of
    // one that is not symbolic.
    #[test]
    fn a_missing_symbolic_icon_is_drawn_as_the_one_of_a_wider_meaning() {
        let mut theme = IconTheme::with_name_and_roots("MiniTheme", roots());
        let palette = Palette::for_color(Rgba::TRANSPARENT);
        let mut drawn = |name: &str| theme.render(name, 16, 1, false, &palette).expect("drawn");
        let wanted = drawn("document-open-symbolic");
        let missing = drawn("no-such-icon");
        assert!(Rc::ptr_eq(
            &drawn("document-open-recent-old-symbolic"),
            &wanted
        ));
        assert!(Rc::ptr_eq(&drawn("document-shut-symbolic"), &missing));
        assert!(Rc::ptr_eq(&drawn("document-open-recent"), &missing));
    }

    // The same request twice is the same allocation, not two.
    // Mutation check: skip the render cache and `Rc::ptr_eq` fails.
    #[test]
    fn an_identical_render_request_is_served_from_the_cache() {
        let mut theme = IconTheme::with_name_and_roots("MiniTheme", roots());
        let palette = Palette::for_color(Rgba::TRANSPARENT);
        let first = theme
            .render("document-open", 16, 1, false, &palette)
            .expect("rendered");
        let second = theme
            .render("document-open", 16, 1, false, &palette)
            .expect("rendered");
        assert!(Rc::ptr_eq(&first, &second));
        assert_eq!(theme.render_cache_len(), 1);
    }

    // A palette change makes another image, but of the same drawing.
    // Mutation check: put the palette in the picture's key.
    #[test]
    fn a_palette_change_draws_nothing_again() {
        let mut theme = IconTheme::with_name_and_roots("MiniTheme", roots());
        let blue = Palette::for_color(Rgba {
            r: 0.0,
            g: 0.0,
            b: 1.0,
            a: 1.0,
        });
        let red = Palette::for_color(Rgba {
            r: 1.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        });
        let a = theme
            .render("document-open", 16, 1, true, &blue)
            .expect("rendered");
        let b = theme
            .render("document-open", 16, 1, true, &red)
            .expect("rendered");
        assert!(!Rc::ptr_eq(&a, &b));
        assert_eq!(theme.render_cache_len(), 2);
        assert_eq!(theme.pictures.len(), 1);
    }

    // The same file at the same size and palette, asked for once recoloured
    // and once verbatim, is two rasterisations -- which is exactly the pair
    // `-gtk-recolor(url(a.svg))` and a `url(a.svg)` arm of `-gtk-scaled()`
    // produce (`paint/icon.rs`'s `render_path` call sites pass `true` and
    // `false` for the same path).
    // Mutation check: drop `symbolic` from `PictureKey` and the cache length
    // is 1 and the two handles are the same allocation.
    #[test]
    fn a_recoloured_render_and_a_verbatim_one_are_not_the_same_cache_entry() {
        let mut theme = IconTheme::with_name_and_roots("MiniTheme", roots());
        let palette = Palette::for_color(Rgba {
            r: 1.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        });
        // A path that does *not* name itself symbolic, so the `symbolic`
        // argument is the only thing that differs between the two renders.
        let path = roots()[0].join("MiniTheme/scalable/actions/document-open.svg");
        let recoloured = theme
            .render_path(path.clone(), 16, 1, true, &palette)
            .expect("rendered");
        let verbatim = theme
            .render_path(path, 16, 1, false, &palette)
            .expect("rendered");
        assert!(!Rc::ptr_eq(&recoloured, &verbatim));
        assert_eq!(theme.render_cache_len(), 2);
    }

    // An unrenderable file falls through to image-missing rather than
    // returning nothing -- otherwise one corrupt PNG in a theme paints a
    // hole.
    // Mutation check: return None on a render failure and the assertion
    // fails.
    #[test]
    fn an_undecodable_icon_falls_back_to_image_missing() {
        let mut theme = IconTheme::with_name_and_roots("MiniTheme", roots());
        let palette = Palette::for_color(Rgba::TRANSPARENT);
        let image = theme
            .render("broken", 16, 1, false, &palette)
            .expect("fell back to image-missing");
        assert_eq!(image.width(), 16);
    }

    // The caches are bounded and are emptied together.
    // Mutation check: leave one out of `clear_caches`.
    #[test]
    fn the_render_caches_are_bounded_and_cleared_together() {
        let mut theme = IconTheme::with_name_and_roots("MiniTheme", roots());
        for i in 0..super::MAX_RENDER_CACHE + 8 {
            let palette = Palette::for_color(Rgba {
                r: (i % 256) as f32 / 255.0,
                g: 0.0,
                b: 0.0,
                a: 1.0,
            });
            let _ = theme.render("document-open", 16, 1, true, &palette);
        }
        assert!(theme.render_cache_len() <= super::MAX_RENDER_CACHE);
        theme.clear_caches();
        assert_eq!(theme.render_cache_len(), 0);
        assert!(theme.pictures.is_empty());
        assert!(theme.source.is_none());
        assert_eq!(theme.lookup_cache_len(), 0);
    }
}

#[cfg(test)]
mod size_tests {
    use super::DirKind;

    // The spec's `DirectoryMatchesSize` for `Type=Fixed`: a match at exactly
    // `Size`, and only at the directory's own `Scale`.
    // Mutation check: relax the scale equality to `true` and the third
    // assertion passes when it must not.
    #[test]
    fn a_fixed_directory_matches_only_its_exact_size_and_scale() {
        let dir = DirKind::Fixed { size: 16 };
        assert!(dir.matches(1, 16, 1));
        assert!(!dir.matches(1, 17, 1));
        assert!(!dir.matches(1, 16, 2));
        assert!(dir.matches(2, 16, 2));
    }

    // `Type=Scalable` matches anywhere in `[MinSize, MaxSize]`, at its scale.
    // Mutation check: make the bounds exclusive (`min < size`) and the
    // `matches(1, 8, 1)` boundary assertion fails.
    #[test]
    fn a_scalable_directory_matches_its_whole_range_inclusive() {
        let dir = DirKind::Scalable { min: 8, max: 512 };
        assert!(dir.matches(1, 8, 1));
        assert!(dir.matches(1, 128, 1));
        assert!(dir.matches(1, 512, 1));
        assert!(!dir.matches(1, 7, 1));
        assert!(!dir.matches(1, 513, 1));
    }

    // `Type=Threshold` matches `Size ± Threshold`.
    // Mutation check: drop the `+ threshold` half and `matches(1, 26, 1)`
    // fails.
    #[test]
    fn a_threshold_directory_matches_size_plus_or_minus_threshold() {
        let dir = DirKind::Threshold {
            size: 24,
            threshold: 2,
        };
        assert!(dir.matches(1, 22, 1));
        assert!(dir.matches(1, 24, 1));
        assert!(dir.matches(1, 26, 1));
        assert!(!dir.matches(1, 21, 1));
        assert!(!dir.matches(1, 27, 1));
    }

    // `DirectorySizeDistance`, which is what picks the *closest* directory
    // once no directory matched exactly. Distances are in device pixels:
    // `size * scale` against the directory's `Size * Scale`.
    // Mutation check: compare `size` against `Size` without multiplying
    // either by its scale and the `(2, 16, 1)` assertion returns 0.
    #[test]
    fn size_distance_is_measured_in_device_pixels() {
        assert_eq!(DirKind::Fixed { size: 16 }.distance(1, 32, 1), 16);
        assert_eq!(DirKind::Fixed { size: 16 }.distance(1, 8, 1), 8);
        assert_eq!(DirKind::Fixed { size: 16 }.distance(2, 16, 1), 16);
        assert_eq!(
            DirKind::Scalable { min: 8, max: 512 }.distance(1, 600, 1),
            88
        );
        assert_eq!(DirKind::Scalable { min: 8, max: 512 }.distance(1, 4, 1), 4);
        assert_eq!(
            DirKind::Scalable { min: 8, max: 512 }.distance(1, 128, 1),
            0
        );
        assert_eq!(
            DirKind::Threshold {
                size: 24,
                threshold: 2
            }
            .distance(1, 30, 1),
            4
        );
        assert_eq!(
            DirKind::Threshold {
                size: 24,
                threshold: 2
            }
            .distance(1, 10, 1),
            12
        );
    }

    // `index.theme` is untrusted: `Size=4294967295` is a legal-looking line.
    // Mutation check: do the arithmetic in `u32` instead of `u64` and this
    // panics with "attempt to multiply with overflow" in a debug build.
    #[test]
    fn hostile_sizes_saturate_instead_of_overflowing() {
        let huge = DirKind::Fixed { size: u32::MAX };
        assert_eq!(huge.distance(u32::MAX, 1, 1), u32::MAX);
        // Reconciliation (Task 1): the plan's own assertion here negated
        // this call, but `Fixed { size: u32::MAX }.matches(u32::MAX,
        // u32::MAX, u32::MAX)` is an exact size-and-scale match by
        // `DirectoryMatchesSize`'s own rule (dir_scale == scale, and
        // fixed == size) — the correct read of a hostile-but-consistent
        // input is "matches", not "doesn't". Corrected to match the
        // (unmodified) implementation above, which is the spec-exact one.
        assert!(huge.matches(u32::MAX, u32::MAX, u32::MAX));
        let scalable = DirKind::Scalable {
            min: u32::MAX,
            max: 0,
        };
        assert_eq!(scalable.distance(u32::MAX, u32::MAX, u32::MAX), u32::MAX);
        assert!(!scalable.matches(1, u32::MAX, 1));
        let threshold = DirKind::Threshold {
            size: 0,
            threshold: u32::MAX,
        };
        // Reconciliation (Task 1): the plan's assertion here expected `0`,
        // but `want = size * scale = u32::MAX * u32::MAX` (computed in u64,
        // no overflow) vastly exceeds `hi = nominal.saturating_add(threshold)
        // = u32::MAX`, so the correctly-saturated distance is `u32::MAX`,
        // consistent with the `huge`/`scalable` cases just above — not `0`.
        assert_eq!(threshold.distance(1, u32::MAX, u32::MAX), u32::MAX);
        assert!(threshold.matches(1, 0, 1));
    }
}
