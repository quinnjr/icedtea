//! The fonts that titles are drawn with. They are read once, and again on a thread of their own
//! when a title lacks a glyph, as some may have been installed since.

use std::collections::HashSet;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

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

struct Reading {
    /// The fonts, if they are others than before.
    system: Option<FontSystem>,
    took: Duration,
}

pub(crate) struct Fonts {
    read: Read,
    rest: Rest,
    /// Not before something is drawn: it takes tens of milliseconds, and most tests draw nothing.
    loaded: Option<(FontSystem, SwashCache)>,
    /// When they may be read again.
    next: Instant,
    reading: Option<Receiver<Reading>>,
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
            next: Instant::now(),
            reading: None,
            wake: None,
        }
    }

    /// What wakes the loop when there are others.
    pub(crate) fn set_wake(&mut self, wake: Option<UnixStream>) {
        self.wake = wake;
    }

    pub(crate) fn get(&mut self) -> (&mut FontSystem, &mut SwashCache) {
        let (system, swash) = self.loaded.get_or_insert_with(|| {
            let begun = Instant::now();
            let system = (self.read)();
            self.next = Instant::now() + self.rest.after(begun.elapsed());
            (system, SwashCache::new())
        });
        (system, swash)
    }

    /// Something was drawn that has no glyph in any of the fonts: look whether there are others, as
    /// soon as that may be.
    pub(crate) fn lack_a_glyph(&mut self) {
        let Some((system, _)) = self.loaded.as_ref().filter(|_| self.reading.is_none()) else {
            return;
        };
        let known = faces(system);
        let next = self.next;
        let read = self.read.clone();
        let wake = self.wake.as_ref().and_then(|wake| wake.try_clone().ok());
        let (done, reading) = crossbeam_channel::bounded(1);
        let begun = std::thread::Builder::new()
            .name("icedtea-fonts".to_string())
            .spawn(move || {
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
                let begun = Instant::now();
                let system = Some(read()).filter(|system| faces(system) != known);
                let has_others = system.is_some();
                let took = begun.elapsed();
                let is_awaited = done.send(Reading { system, took }).is_ok();
                if let Some(wake) = wake.filter(|_| has_others && is_awaited) {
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
        let Some(system) = reading.and_then(|reading| reading.system) else {
            return false;
        };
        // The glyphs are kept by the number of their font, which is that of another now.
        self.loaded = Some((system, SwashCache::new()));
        true
    }
}

fn faces(system: &FontSystem) -> HashSet<(Option<PathBuf>, u32, String)> {
    let faces = system.db().faces().map(|face| {
        let path = match &face.source {
            fontdb::Source::File(path) | fontdb::Source::SharedFile(path, _) => Some(path.clone()),
            fontdb::Source::Binary(_) => None,
        };
        (path, face.index, face.post_script_name.clone())
    });
    faces.collect()
}
