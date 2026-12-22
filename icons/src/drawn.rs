//! What helpers have drawn, for every thread of the program.
//!
//! The thread that shows an icon must not wait for a helper to draw it. One
//! that may does so ahead of it ([`AppIcons::prepare`](crate::desktop::AppIcons::prepare)),
//! and leaves the pixels here. Files that cannot be drawn are remembered too:
//! each costs whoever comes across it first, and nobody after.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::helper::{Helper, Job, MAX_SIZES, NoImage};
use crate::render::pixel_size;
use crate::theme::{IconFile, Palette, mtime_of};

/// The most bytes of pixels kept: the icons of a thousand apps, at every size
/// the shell shows them.
const MAX_KEPT: usize = 32 * 1024 * 1024;

/// The most files remembered as not to be drawn.
const MAX_FAILED: usize = 4096;

/// How long a file that was late is left alone, the first time and at most: it
/// is twice as long each time. It may be the machine that was slow, and not the
/// file.
const LATE_PAUSE: Duration = Duration::from_secs(10);
const LONGEST_PAUSE: Duration = Duration::from_secs(3600);

/// A file as it was at one time.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Version {
    pub path: PathBuf,
    pub mtime: u64,
}

/// One drawing of it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Drawing {
    file: Version,
    px: i32,
    /// The colours a symbolic one was drawn in.
    palette: Option<[u32; 4]>,
}

/// A file that was not drawn.
#[derive(Clone, Copy, Debug)]
struct Failure {
    /// How often it was late; 0 for one that cannot be drawn.
    late: u32,
    at: Instant,
}

#[derive(Default)]
struct Kept {
    pixels: HashMap<Drawing, Arc<[u8]>>,
    bytes: usize,
    failed: HashMap<Version, Failure>,
}

static KEPT: LazyLock<Mutex<Kept>> = LazyLock::new(Mutex::default);

fn kept() -> MutexGuard<'static, Kept> {
    KEPT.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How long a file is left alone after it was late for the `late`th time.
fn pause(late: u32) -> Duration {
    let doubled = 2_u32.saturating_pow(late.saturating_sub(1));
    LATE_PAUSE.saturating_mul(doubled).min(LONGEST_PAUSE)
}

impl Failure {
    /// Whether to try again.
    fn is_over(&self) -> bool {
        self.late > 0 && self.at.elapsed() >= pause(self.late)
    }
}

impl Kept {
    fn fails(&self, file: &Version, again: bool) -> bool {
        let failure = self.failed.get(file);
        failure.is_some_and(|failure| !failure.is_over() && !(again && failure.late > 0))
    }

    fn keep(&mut self, drawing: Drawing, pixels: Arc<[u8]>) {
        if self.bytes + pixels.len() > MAX_KEPT {
            self.pixels.clear();
            self.bytes = 0;
        }
        self.bytes += pixels.len();
        if let Some(before) = self.pixels.insert(drawing, pixels) {
            self.bytes -= before.len();
        }
    }

    fn fail(&mut self, file: Version, why: NoImage) {
        if self.failed.len() >= MAX_FAILED {
            self.failed.clear();
        }
        let failure = self.failed.entry(file).or_insert(Failure {
            late: 0,
            at: Instant::now(),
        });
        failure.at = Instant::now();
        failure.late = match why {
            NoImage::Never => 0,
            NoImage::Late => failure.late.saturating_add(1),
        };
    }
}

/// A file to draw, and how.
#[derive(Clone, Debug)]
pub(crate) struct Wanted {
    pub file: Version,
    pub symbolic: bool,
    pub palette: Palette,
    pub sizes: Vec<(u32, u32)>,
}

impl Wanted {
    /// `file` as it is now. `None` if it is not there.
    pub(crate) fn new(
        file: &IconFile,
        sizes: Vec<(u32, u32)>,
        palette: &Palette,
    ) -> Option<Wanted> {
        Some(Wanted {
            file: Version {
                path: file.path.clone(),
                mtime: mtime_of(&file.path)?,
            },
            symbolic: crate::symbolic::is_symbolic(file),
            palette: *palette,
            sizes,
        })
    }

    fn drawing(&self, (size, scale): (u32, u32)) -> Drawing {
        Drawing {
            file: self.file.clone(),
            px: pixel_size(size, scale),
            palette: self.symbolic.then(|| self.palette.key()),
        }
    }
}

/// Have `helper` draw what there is not yet of `wanted`, with `patience` for
/// each file. One that was late is left alone for a while, unless this is to
/// try it `again`. Returns those that were late now.
pub(crate) fn draw(
    helper: &Helper,
    mut wanted: Vec<Wanted>,
    patience: Duration,
    again: bool,
) -> HashSet<Version> {
    {
        let kept = kept();
        for want in &mut wanted {
            let mut sides = HashSet::new();
            let sizes = std::mem::take(&mut want.sizes);
            want.sizes = sizes
                .into_iter()
                .filter(|size| {
                    let drawing = want.drawing(*size);
                    sides.insert(drawing.px) && !kept.pixels.contains_key(&drawing)
                })
                .take(MAX_SIZES)
                .collect();
        }
        wanted.retain(|want| !want.sizes.is_empty() && !kept.fails(&want.file, again));
    }
    let jobs: Vec<Job> = wanted
        .iter()
        .map(|want| Job {
            icon: want.file.path.clone().into_os_string(),
            symbolic: want.symbolic,
            palette: want.palette,
            sizes: want.sizes.clone(),
        })
        .collect();
    let late = Mutex::new(HashSet::new());
    helper.draw_all(&jobs, patience, |at, drawn| {
        let want = &wanted[at];
        let mut kept = kept();
        match drawn {
            Ok(all) => {
                kept.failed.remove(&want.file);
                for (size, pixels) in want.sizes.iter().zip(all) {
                    kept.keep(want.drawing(*size), pixels.into());
                }
            }
            Err(why) => {
                tracing::debug!(path = %want.file.path.display(), ?why, "an icon was not drawn");
                kept.fail(want.file.clone(), why);
                if why == NoImage::Late {
                    let mut late = late.lock().unwrap_or_else(PoisonError::into_inner);
                    late.insert(want.file.clone());
                }
            }
        }
    });
    late.into_inner().unwrap_or_else(PoisonError::into_inner)
}

/// The pixels of `wanted` at its first size and how many there are a side,
/// drawn now if they are not there. If that takes too long, those of the
/// largest size there is.
pub(crate) fn pixels(
    helper: &Helper,
    wanted: Wanted,
    patience: Duration,
) -> Option<(i32, Arc<[u8]>)> {
    let drawing = wanted.drawing(*wanted.sizes.first()?);
    let find = || {
        let found = kept().pixels.get(&drawing).cloned();
        found.map(|pixels| (drawing.px, pixels))
    };
    find().or_else(|| {
        draw(helper, vec![wanted], patience, false);
        find().or_else(|| {
            let kept = kept();
            let same = |of: &Drawing| of.file == drawing.file && of.palette == drawing.palette;
            let others = kept.pixels.iter().filter(|(of, _)| same(of));
            let (of, pixels) = others.max_by_key(|(of, _)| of.px)?;
            Some((of.px, Arc::clone(pixels)))
        })
    })
}

/// Whether the file at `path` was not drawn for lack of time, and may be yet.
pub(crate) fn is_late(path: &Path, mtime: Option<u64>) -> bool {
    late(path, mtime).is_some()
}

/// Whether one that [was late](is_late) is to be left alone for now.
pub(crate) fn is_waiting(path: &Path, mtime: Option<u64>) -> bool {
    late(path, mtime).is_some_and(|failure| !failure.is_over())
}

fn late(path: &Path, mtime: Option<u64>) -> Option<Failure> {
    let file = Version {
        path: path.to_path_buf(),
        mtime: mtime?,
    };
    let failure = kept().failed.get(&file).copied()?;
    (failure.late > 0).then_some(failure)
}
