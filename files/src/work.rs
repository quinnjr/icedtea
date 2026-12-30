//! What takes a disk, on threads. Each folder has one of its own: one on a disk that is gone may
//! never end, and holds up no other.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use icedtea_ui::view::InboxSender;
use jiff::Zoned;

use crate::core::Msg;
use crate::listing::{self, Failure, Folder, Sorting};

/// After how long the user is told that a place does not answer.
pub const PATIENCE: Duration = Duration::from_secs(10);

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

    /// Read the folder at `path` instead of any other that is being read.
    pub fn list(&self, number: u64, path: PathBuf, sorting: Sorting) {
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
            worker.read(number, &path, sorting);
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

    fn read(&self, number: u64, path: &std::path::Path, sorting: Sorting) {
        let is_wanted = || self.wanted.load(Ordering::Relaxed) == number;
        let names = listing::read_names(path, |count| {
            let _ = self.tx.send(Msg::Counted { number, count });
            is_wanted()
        });
        let mut entries = match names {
            Ok(Some(entries)) => entries,
            Ok(None) => return,
            Err(failure) => return self.tell(number, Err(failure)),
        };
        // Those by date and by size have to wait for these.
        if matches!(sorting.by, listing::By::Name | listing::By::Type) {
            let names = Folder::new(entries, sorting);
            entries = names.entries().to_vec();
            self.tell(number, Ok(names));
        }
        if listing::read_facts(path, &mut entries, is_wanted).is_some() {
            let mut folder = Folder::new(entries, sorting);
            folder.free = listing::free(path);
            self.tell(number, Ok(folder));
        }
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
