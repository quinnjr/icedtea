//! The fonts that titles are drawn with. They are read once, and again on a thread of their own
//! when a title lacks a glyph, as some may have been installed since.

use std::collections::{HashMap, HashSet};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use cosmic_text::{FontSystem, SwashCache, fontdb};
use crossbeam_channel::{Receiver, TryRecvError};

/// For how long the fonts are not read again after they were.
#[derive(Clone, Copy)]
pub(crate) struct Rest {
    pub(crate) least: Duration,
    /// How many times as long as reading them took, up to [`LONGEST_REST`].
    pub(crate) times: u32,
}

const REST: Rest = Rest {
    least: Duration::from_secs(10),
    times: 20,
};
const LONGEST_REST: Duration = Duration::from_secs(60);

impl Rest {
    fn after(self, took: Duration) -> Duration {
        let rest = took.saturating_mul(self.times).min(LONGEST_REST);
        self.least.max(rest)
    }
}

type Read = Arc<dyn Fn() -> FontSystem + Send + Sync>;

type Faces = HashSet<Face>;

struct Reading {
    /// The fonts, if they are others than before.
    system: Option<(FontSystem, Faces)>,
    took: Duration,
}

pub(crate) struct Fonts {
    read: Read,
    rest: Rest,
    /// Not before something is drawn: it takes tens of milliseconds, and most tests draw nothing.
    loaded: Option<(FontSystem, SwashCache)>,
    /// What there was when they were read.
    faces: Arc<Faces>,
    /// When they may be read again.
    next: Instant,
    reading: Option<Receiver<Reading>>,
    /// Whether a glyph was lacking since the fonts were last looked at.
    is_asked: Arc<AtomicBool>,
    wake: Option<UnixStream>,
}

impl Default for Fonts {
    fn default() -> Self {
        Self::new(Arc::new(FontSystem::new), REST)
    }
}

impl Fonts {
    pub(crate) fn new(read: Read, rest: Rest) -> Self {
        Fonts {
            read,
            rest,
            loaded: None,
            faces: Arc::default(),
            next: Instant::now(),
            reading: None,
            is_asked: Arc::default(),
            wake: None,
        }
    }

    /// What wakes the loop when they were read again.
    pub(crate) fn set_wake(&mut self, wake: Option<UnixStream>) {
        self.wake = wake;
    }

    pub(crate) fn get(&mut self) -> (&mut FontSystem, &mut SwashCache) {
        let (system, swash) = self.loaded.get_or_insert_with(|| {
            let begun = Instant::now();
            let system = (self.read)();
            self.faces = Arc::new(faces(&system));
            self.next = Instant::now() + self.rest.after(begun.elapsed());
            (system, SwashCache::new())
        });
        (system, swash)
    }

    /// Something was drawn that has no glyph in any of the fonts: look whether there are others, as
    /// soon as that may be. Once more if they are just being looked at.
    pub(crate) fn lack_a_glyph(&mut self) {
        self.is_asked.store(true, Ordering::SeqCst);
        if self.loaded.is_none() || self.reading.is_some() {
            return;
        }
        let known = self.faces.clone();
        let is_asked = self.is_asked.clone();
        let next = self.next;
        let read = self.read.clone();
        let wake = self.wake.as_ref().and_then(|wake| wake.try_clone().ok());
        let (done, reading) = crossbeam_channel::bounded(1);
        let begun = std::thread::Builder::new()
            .name("icedtea-fonts".to_string())
            .spawn(move || {
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
                let begun = Instant::now();
                is_asked.store(false, Ordering::SeqCst);
                let system = read();
                let faces = faces(&system);
                let system = (faces != *known).then_some((system, faces));
                let took = begun.elapsed();
                let is_awaited = done.send(Reading { system, took }).is_ok();
                if let Some(wake) = wake.filter(|_| is_awaited) {
                    crate::backend::wake(&wake);
                }
            });
        match begun {
            Ok(_) => self.reading = Some(reading),
            Err(err) => tracing::warn!(%err, "the fonts are not read again"),
        }
    }

    #[cfg(test)]
    pub(crate) fn is_reading(&self) -> bool {
        self.reading.is_some()
    }

    /// Whether there are others since the last time.
    pub(crate) fn drain(&mut self) -> bool {
        let Some(reading) = &self.reading else {
            return false;
        };
        let reading = match reading.try_recv() {
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => None,
            Ok(reading) => Some(reading),
        };
        self.reading = None;
        let took = reading.as_ref().map_or(Duration::ZERO, |it| it.took);
        self.next = Instant::now() + self.rest.after(took);
        let is_asked = self.is_asked.swap(false, Ordering::SeqCst);
        let Some((system, faces)) = reading.and_then(|reading| reading.system) else {
            if is_asked {
                self.lack_a_glyph();
            }
            return false;
        };
        // The glyphs are kept by the number of their font, which is that of another now.
        self.loaded = Some((system, SwashCache::new()));
        self.faces = Arc::new(faces);
        true
    }
}

/// A face, and how its file was: that may be another by the same name.
type Face = (Option<(PathBuf, u64, Option<SystemTime>)>, u32, String);

fn faces(system: &FontSystem) -> Faces {
    let mut files = HashMap::new();
    let faces = system.db().faces().map(|face| {
        let file = match &face.source {
            fontdb::Source::File(path) | fontdb::Source::SharedFile(path, _) => {
                let (size, changed) = *files.entry(path).or_insert_with(|| {
                    let file = std::fs::metadata(path).ok();
                    let changed = file.as_ref().and_then(|file| file.modified().ok());
                    (file.map_or(0, |file| file.len()), changed)
                });
                Some((path.clone(), size, changed))
            }
            fontdb::Source::Binary(_) => None,
        };
        (file, face.index, face.post_script_name.clone())
    });
    faces.collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read as _;
    use std::path::Path;
    use std::sync::atomic::AtomicUsize;

    /// Some font of this machine, alone in a directory.
    fn font_in(dir: &Path) -> PathBuf {
        let system = FontSystem::new();
        let path = system.db().faces().find_map(|face| match &face.source {
            fontdb::Source::File(path) | fontdb::Source::SharedFile(path, _) => Some(path.clone()),
            fontdb::Source::Binary(_) => None,
        });
        let to = dir.join("font");
        std::fs::copy(path.expect("a font"), &to).expect("a copy");
        to
    }

    fn only(path: &Path) -> FontSystem {
        let mut db = fontdb::Database::new();
        db.load_font_file(path).expect("a font");
        FontSystem::new_with_locale_and_db("en-US".to_string(), db)
    }

    fn grow(path: &Path) {
        let file = std::fs::File::options().append(true).open(path);
        std::io::Write::write_all(&mut file.expect("the font"), &[0; 64]).expect("more of it");
    }

    const NO_REST: Rest = Rest {
        least: Duration::ZERO,
        times: 0,
    };

    /// With the other end of what wakes the loop.
    fn fonts(read: Read) -> (Fonts, UnixStream) {
        let (wake, woken) = UnixStream::pair().expect("a pair");
        let limit = Some(Duration::from_secs(60));
        woken.set_read_timeout(limit).expect("a limit");
        let mut fonts = Fonts::new(read, NO_REST);
        fonts.set_wake(Some(wake));
        fonts.get();
        (fonts, woken)
    }

    fn drain(fonts: &mut Fonts, woken: &mut UnixStream) -> bool {
        woken.read_exact(&mut [0]).expect("it wakes the loop");
        fonts.drain()
    }

    /// A font that comes in the place of another by its name is another.
    // Mutation checks: compare the names only; look at the files as a glyph is lacking.
    #[test]
    fn a_font_with_more_in_it_is_another() {
        let dir = tempfile::tempdir().expect("a directory");
        let path = font_in(dir.path());
        let at = path.clone();
        let (mut fonts, mut woken) = fonts(Arc::new(move || only(&at)));
        fonts.lack_a_glyph();
        assert!(!drain(&mut fonts, &mut woken), "it is the same");
        grow(&path);
        fonts.lack_a_glyph();
        assert!(drain(&mut fonts, &mut woken), "it is another");
        fonts.lack_a_glyph();
        assert!(!drain(&mut fonts, &mut woken), "it is the same again");
    }

    /// A font that comes while they are being read, and is not among them, is found all the same.
    // Mutation checks: forget what is lacking meanwhile; wake the loop only for others; look again
    // for what was lacking before they were read, too.
    #[test]
    fn what_is_lacking_during_a_reading_is_looked_for_again() {
        let dir = tempfile::tempdir().expect("a directory");
        let path = font_in(dir.path());
        let (begins, begun) = crossbeam_channel::unbounded();
        let (go_on, goes_on) = crossbeam_channel::unbounded::<()>();
        let reads = Arc::new(AtomicUsize::new(0));
        let (at, count) = (path.clone(), reads.clone());
        let read = move || {
            let system = only(&at);
            if count.fetch_add(1, Ordering::SeqCst) == 1 {
                begins.send(()).expect("it is awaited");
                let limit = Duration::from_secs(60);
                goes_on.recv_timeout(limit).expect("it goes on");
            }
            system
        };
        let (mut fonts, mut woken) = fonts(Arc::new(read));
        fonts.lack_a_glyph();
        let limit = Duration::from_secs(60);
        begun.recv_timeout(limit).expect("they are read");
        fonts.lack_a_glyph();
        go_on.send(()).expect("it waits");
        assert!(!drain(&mut fonts, &mut woken), "nothing is new yet");
        assert!(fonts.is_reading(), "it does not look again");
        assert!(!drain(&mut fonts, &mut woken), "nothing is new yet");
        assert!(!fonts.is_reading(), "it looks for ever");

        // Read, and not taken in yet.
        fonts.lack_a_glyph();
        woken.read_exact(&mut [0]).expect("it wakes the loop");
        grow(&path);
        fonts.lack_a_glyph();
        assert!(!fonts.drain(), "nothing is new yet");
        assert!(drain(&mut fonts, &mut woken), "it is not found");
        assert!(!fonts.is_reading(), "it was found");
        assert_eq!(reads.load(Ordering::SeqCst), 5);

        // One look is enough for what is lacking before it.
        fonts.next = Instant::now() + Duration::from_secs(1);
        fonts.lack_a_glyph();
        fonts.lack_a_glyph();
        assert!(!drain(&mut fonts, &mut woken), "nothing is new");
        assert!(!fonts.is_reading(), "it looks twice");
    }
}
