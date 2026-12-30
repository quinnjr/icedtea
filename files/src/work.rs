//! What takes a disk, on threads. Each folder has one of its own: one on a disk that is gone may
//! never end, and holds up no other.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use icedtea_ui::view::InboxSender;
use jiff::Zoned;

use crate::core::Msg;
use crate::listing::{self, Entry, Failure, Folder, Part, Sorting};

/// After how long the user is told that a place does not answer.
pub const PATIENCE: Duration = Duration::from_secs(10);

/// How often one that is read says how far it is: in items, and at least so often if it goes on.
const STEP: usize = 1024;
const OFTEN: Duration = Duration::from_secs(1);

/// How many folders may be read at the same time. More than one is only if some do not answer.
const MOST: usize = 8;

/// Reads and sorts folders for one window.
#[derive(Clone)]
pub struct Worker {
    tx: InboxSender<Msg>,
    /// The number of the folder that is wanted.
    wanted: Arc<AtomicU64>,
    running: Arc<AtomicUsize>,
}

/// One that is running.
struct Running(Arc<AtomicUsize>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Worker {
    #[must_use]
    pub fn new(tx: InboxSender<Msg>) -> Self {
        Self {
            tx,
            wanted: Arc::default(),
            running: Arc::default(),
        }
    }

    /// Read the folder at `path` instead of any other that is being read. `known` is what was read
    /// of it before.
    pub fn list(&self, number: u64, path: PathBuf, sorting: Sorting, known: Option<Arc<Folder>>) {
        self.wanted.store(number, Ordering::Relaxed);
        if self.running.fetch_add(1, Ordering::Relaxed) >= MOST {
            self.running.fetch_sub(1, Ordering::Relaxed);
            let why = "Too many places do not answer.".to_owned();
            self.tell(number, Err(Failure::Refused(why)));
            return;
        }
        let running = Running(Arc::clone(&self.running));
        let worker = self.clone();
        let read = move || {
            let _running = running;
            worker.read(number, &path, sorting, known.as_deref());
        };
        if let Err(err) = std::thread::Builder::new()
            .name("files-list".into())
            .spawn(read)
        {
            self.tell(
                number,
                Err(Failure::Refused(format!("No thread for it: {err}."))),
            );
        }
    }

    fn read(&self, number: u64, path: &Path, sorting: Sorting, known: Option<&Folder>) {
        let is_wanted = || self.wanted.load(Ordering::Relaxed) == number;
        let mut told = Instant::now();
        let mut tell_count = |count: usize| {
            if count % STEP == 0 || told.elapsed() >= OFTEN {
                told = Instant::now();
                let _ = self.tx.send(Msg::Counted { number, count });
            }
        };
        let names = listing::read_names(path, |count| {
            tell_count(count);
            is_wanted()
        });
        let mut entries = match names {
            Ok(Some(entries)) => entries,
            Ok(None) => return,
            Err(failure) => return self.tell(number, Err(failure)),
        };
        if let Some(known) = known {
            listing::remember(&mut entries, known);
        }
        // What is there is told of before what may never answer is asked for.
        self.tell_so_far(number, &entries, sorting);
        // However slow it is, it answers.
        let count = entries.len();
        let mut go_on = || {
            tell_count(count);
            is_wanted()
        };
        if listing::read_facts(path, &mut entries, Part::Near, &mut go_on).is_none() {
            return;
        }
        let has = |part: Part| entries.iter().any(|entry| part.has(entry));
        if has(Part::Near) && has(Part::Far) {
            self.tell_so_far(number, &entries, sorting);
        }
        if listing::read_facts(path, &mut entries, Part::Far, go_on).is_some() {
            let mut folder = Folder::new(entries, sorting);
            folder.free = listing::free(path);
            self.tell(number, Ok(folder));
        }
    }

    fn tell_so_far(&self, number: u64, entries: &[Entry], sorting: Sorting) {
        let mut folder = Folder::new(entries.to_vec(), sorting);
        folder.is_whole = false;
        self.tell(number, Ok(folder));
    }

    fn tell(&self, number: u64, result: Result<Folder, Failure>) {
        let _ = self.tx.send(Msg::Listed {
            number,
            result: result.map(Arc::new),
            now: Zoned::now(),
        });
    }

    pub fn sort(&self, number: u64, folder: Arc<Folder>, sorting: Sorting) {
        let tx = self.tx.clone();
        let sort = move || {
            let folder = Arc::new(folder.sorted(sorting));
            let _ = tx.send(Msg::Sorted { number, folder });
        };
        if let Err(err) = std::thread::Builder::new()
            .name("files-sort".into())
            .spawn(sort)
        {
            tracing::warn!(%err, "no thread to sort a folder; it stays as it is");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::listing::By;
    use icedtea_ui::view::Inbox;

    /// What a worker tells, once all of it is there.
    fn told(inbox: &Inbox<Msg>) -> Vec<Arc<Folder>> {
        let mut told = Vec::new();
        let start = Instant::now();
        while !told
            .last()
            .is_some_and(|folder: &Arc<Folder>| folder.is_whole)
        {
            assert!(start.elapsed() < Duration::from_secs(60), "{told:?}");
            match inbox.try_recv() {
                Some(Msg::Listed { result, .. }) => told.push(result.expect("read")),
                _ => std::thread::sleep(Duration::from_millis(1)),
            }
        }
        told
    }

    /// The names are there first in any order, then what is said of files, and at last what may
    /// never answer: where links lead.
    // Mutation checks: wait for all of it by date or by size; follow links with the names.
    #[test]
    fn what_may_never_answer_holds_up_nothing_else() {
        let dir = tempfile::tempdir().expect("a directory");
        std::fs::create_dir(dir.path().join("sub")).expect("made");
        std::os::unix::fs::symlink("sub", dir.path().join("link")).expect("linked");
        std::fs::write(dir.path().join("file"), "12345").expect("written");
        for by in By::ALL {
            let (inbox, tx) = Inbox::new().expect("an inbox");
            let worker = Worker::new(tx);
            worker.list(1, dir.path().to_path_buf(), Sorting::by(by), None);
            let of = |folder: &Arc<Folder>| {
                let entry = |name: &str| folder.get(std::ffi::OsStr::new(name)).expect("there");
                (entry("file").bytes(), entry("link").kind().name)
            };
            assert_eq!(
                told(&inbox).iter().map(of).collect::<Vec<_>>(),
                [(None, "Link"), (Some(5), "Link"), (Some(5), "Folder")],
                "{by:?}"
            );
        }
    }
}
