//! What takes a disk, on threads. Each folder has one of its own: one on a disk that is gone may
//! never end, and holds up no other.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use icedtea_ui::icons::heap;
use icedtea_ui::view::InboxSender;
use jiff::Zoned;

use crate::core::Msg;
use crate::listing::{self, Changes, Entry, Failure, Folder, Names, Order, Part};
use crate::watch::{Brake, News, Watch};

/// After how long the user is told that a place does not answer.
pub const PATIENCE: Duration = Duration::from_secs(10);

/// How often one that is read says how far it is: in items, and at least so often if it goes on.
const STEP: usize = 1024;
const OFTEN: Duration = Duration::from_secs(1);

/// How many folders may be read at the same time. More than one is only if some do not answer.
const MOST: usize = 64;

/// How many threads may read the same folder. One that has yet to see that it is not wanted any
/// more does no harm.
const MOST_OF_ONE: usize = 2;

/// Reads and sorts folders for one window.
pub struct Worker {
    reader: Reader,
    /// Who sorts folders again, if there could be one.
    sorts: Option<Sorts>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.reader.runs.close();
    }
}

/// What each thread that reads has.
#[derive(Clone)]
struct Reader {
    tx: InboxSender<Msg>,
    runs: Runs,
}

/// A thread that reads a folder.
#[derive(Debug)]
struct Run {
    id: u64,
    path: PathBuf,
    /// The number that the folder is wanted by.
    number: u64,
    /// When it last got an answer.
    heard: Instant,
    has_names: bool,
    /// It does not ask for what another thread waits for already.
    is_brief: bool,
    /// It is to begin, or to begin anew.
    is_due: bool,
}

impl Run {
    fn is_stuck(&self, now: Instant) -> bool {
        now.duration_since(self.heard) >= PATIENCE
    }
}

#[derive(Debug, Default)]
struct All {
    /// The number of the folder that is wanted.
    wanted: u64,
    next: u64,
    runs: Vec<Run>,
    /// Of the folder that is shown, if it is watched.
    watched: Option<Arc<Brake>>,
}

/// What is being read. A thread that waits for a disk cannot be ended, so none is started to wait
/// for the same.
#[derive(Clone, Debug, Default)]
struct Runs(Arc<Mutex<All>>);

/// What becomes of a folder that is asked for.
#[derive(Debug, PartialEq, Eq)]
enum Start {
    /// It takes a new thread, with this id.
    Thread(u64),
    /// One that is there does it, once it has its answer. Until then the place `is_stuck`, or not.
    Taken {
        is_stuck: bool,
    },
    Refused(&'static str),
}

/// What a thread is to do next.
#[derive(Debug, PartialEq, Eq)]
struct Round {
    number: u64,
    is_brief: bool,
}

impl Runs {
    fn all(&self) -> MutexGuard<'_, All> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Have the folder at `path` read by this number, and no other.
    fn start(&self, number: u64, path: &Path, now: Instant) -> Start {
        let mut all = self.all();
        all.wanted = number;
        if let Some(watched) = all.watched.take() {
            watched.end();
        }
        let is_stuck_at = |run: &Run, has_names| run.is_stuck(now) && run.has_names == has_names;
        let all = &mut *all;
        let mut of_it = all.runs.iter_mut().filter(|run| run.path == path);
        if let Some(run) = of_it.find(|run| is_stuck_at(run, false)) {
            (run.number, run.is_due) = (number, true);
            return Start::Taken { is_stuck: true };
        }
        let above = |run: &&Run| path.starts_with(&run.path) && is_stuck_at(run, false);
        if all.runs.iter().any(|run| above(&run)) {
            return Start::Refused("This place does not answer.");
        }
        // Its names can be had all the same.
        let mut of_it = all.runs.iter_mut().filter(|run| run.path == path);
        let is_brief = match of_it.find(|run| is_stuck_at(run, true)) {
            Some(run) => {
                (run.number, run.is_due) = (number, true);
                true
            }
            None => false,
        };
        let of_it = all.runs.iter_mut().filter(|run| run.path == path);
        let mut quick: Vec<_> = of_it.filter(|run| !run.is_stuck(now)).collect();
        if quick.len() >= MOST_OF_ONE
            && let Some(last) = quick.pop()
        {
            // One that only had to have the names may now have to have all of it.
            (last.number, last.is_due, last.is_brief) = (number, true, is_brief);
            return Start::Taken { is_stuck: false };
        }
        if all.runs.len() >= MOST {
            return Start::Refused("Too many places do not answer.");
        }
        all.next += 1;
        all.runs.push(Run {
            id: all.next,
            path: path.to_path_buf(),
            number,
            heard: now,
            has_names: false,
            is_brief,
            is_due: true,
        });
        Start::Thread(all.next)
    }

    /// What the thread `id` is to do now. After `None` it is no longer one of these, and ends.
    fn next(&self, id: u64) -> Option<Round> {
        let mut all = self.all();
        let wanted = all.wanted;
        let at = all.runs.iter().position(|run| run.id == id)?;
        let run = &mut all.runs[at];
        if !run.is_due || run.number != wanted {
            all.runs.swap_remove(at);
            return None;
        }
        (run.is_due, run.has_names, run.heard) = (false, false, Instant::now());
        Some(Round {
            number: run.number,
            is_brief: run.is_brief,
        })
    }

    /// What is read by this number is watched from now on, unless it is not wanted any more.
    fn watches(&self, number: u64, brake: &Arc<Brake>) -> bool {
        let mut all = self.all();
        let is_wanted = all.wanted == number;
        if is_wanted {
            all.watched = Some(Arc::clone(brake));
        }
        is_wanted
    }

    /// The thread `id` has to ask the disk again about some items of the folder it has read. While
    /// it does it is one of these, so that others know if it hangs. `false` if nobody wants it.
    fn looks_again(&self, id: u64, number: u64, path: &Path) -> bool {
        let mut all = self.all();
        let is_wanted = all.wanted == number;
        if is_wanted {
            all.runs.push(Run {
                id,
                path: path.to_path_buf(),
                number,
                heard: Instant::now(),
                has_names: true,
                is_brief: false,
                is_due: false,
            });
        }
        is_wanted
    }

    /// The thread `id` has nothing to ask the disk now, and is none of these. `false` if it is to
    /// begin anew instead.
    fn rests(&self, id: u64) -> bool {
        let mut all = self.all();
        let is_due = all.runs.iter().any(|run| run.id == id && run.is_due);
        if !is_due {
            all.runs.retain(|run| run.id != id);
        }
        !is_due
    }

    /// Nothing is wanted any more.
    fn close(&self) {
        let mut all = self.all();
        // No folder has this number.
        all.wanted = u64::MAX;
        if let Some(watched) = all.watched.take() {
            watched.end();
        }
    }

    /// The disk has answered the thread `id`. Is it to go on?
    fn goes_on(&self, id: u64) -> bool {
        let mut all = self.all();
        let wanted = all.wanted;
        let mut runs = all.runs.iter_mut();
        runs.find(|run| run.id == id).is_some_and(|run| {
            run.heard = Instant::now();
            run.number == wanted && !run.is_due
        })
    }

    fn has_names(&self, id: u64) {
        let mut all = self.all();
        if let Some(run) = all.runs.iter_mut().find(|run| run.id == id) {
            run.has_names = true;
        }
    }
}

/// Also if its thread panics, or there is none.
struct Ends(Runs, u64);

impl Drop for Ends {
    fn drop(&mut self) {
        self.0.all().runs.retain(|run| run.id != self.1);
    }
}

impl Worker {
    #[must_use]
    pub fn new(tx: InboxSender<Msg>) -> Self {
        let sorts = sorts(tx.clone());
        let runs = Runs::default();
        Self {
            reader: Reader { tx, runs },
            sorts: sorts
                .inspect_err(|err| tracing::warn!(%err, "no thread to sort folders"))
                .ok(),
        }
    }

    /// Read the folder at `path` instead of any other that is being read, and tell of what changes
    /// in it then. `known` is what was read of it before.
    pub fn list(&self, number: u64, path: PathBuf, order: Order, known: Option<Arc<Folder>>) {
        self.reader.list(number, path, order, known);
    }

    /// The user has seen what was told of last.
    pub fn go_on(&self) {
        if let Some(watched) = &self.reader.runs.all().watched {
            watched.release();
        }
    }

    /// Find out whether the folder that is watched is still the one at its path, and have it read
    /// again if not.
    pub fn look_again(&self) {
        if let Some(watched) = &self.reader.runs.all().watched {
            watched.ask();
        }
    }

    /// Have `folder` as it is after `changes` in this order, instead of any that is still to be
    /// made.
    pub fn arrange(
        &self,
        number: u64,
        folder: Arc<Folder>,
        order: Order,
        changes: Option<Arc<Changes>>,
    ) {
        if let Some(sorts) = &self.sorts {
            let _ = sorts.send((number, folder, order, changes));
        }
    }
}

impl Reader {
    fn list(&self, number: u64, path: PathBuf, order: Order, known: Option<Arc<Folder>>) {
        let id = match self.runs.start(number, &path, Instant::now()) {
            Start::Thread(id) => id,
            Start::Taken { is_stuck } => {
                if is_stuck {
                    let _ = self.tx.send(Msg::Stuck(number));
                }
                return;
            }
            Start::Refused(why) => {
                return self.tell(number, Err(Failure::Refused(why.to_owned())));
            }
        };
        let ends = Ends(self.runs.clone(), id);
        let reader = self.clone();
        let read = move || {
            let _ends = ends;
            let mut known = known;
            while let Some(round) = reader.runs.next(id) {
                let watch = reader.read(id, &round, &path, &order, known.as_deref());
                // Of what it had the program keeps a part, and of the folder before nothing.
                known = None;
                heap::closed();
                if let Some(watch) = watch
                    && reader.runs.rests(id)
                {
                    reader.follow(id, round.number, &path, watch);
                }
            }
        };
        let thread = std::thread::Builder::new().name("files-list".into());
        if let Err(err) = thread.spawn(read) {
            let why = format!("No thread for it: {err}.");
            self.tell(number, Err(Failure::Refused(why)));
        }
    }

    /// What is returned is to be followed.
    fn read(
        &self,
        id: u64,
        &Round { number, is_brief }: &Round,
        path: &Path,
        order: &Order,
        known: Option<&Folder>,
    ) -> Option<Watch> {
        let start = Instant::now();
        // First, so that nothing is missed. If this hangs, so would all that comes after it.
        let watch = Watch::on(path).inspect_err(|err| {
            tracing::debug!(%err, "not told of what changes in a folder");
        });
        let mut told = Told::at(Instant::now());
        let mut tell_count = |count: usize| {
            if told.is_due(count, Instant::now()) {
                let _ = self.tx.send(Msg::Counted { number, count });
            }
        };
        let names = listing::read_names(path, listing::MOST_READ, |count| {
            tell_count(count);
            self.runs.goes_on(id)
        });
        let Names {
            mut entries,
            is_cut,
        } = match names {
            Ok(names) => names?,
            Err(failure) => {
                self.tell(number, Err(failure));
                return None;
            }
        };
        self.runs.has_names(id);
        if let Some(known) = known {
            listing::remember(&mut entries, known);
        }
        // What is there is told of before what may never answer is asked for.
        let tell_so_far = |entries: &[Entry]| {
            let mut folder = Folder::new(entries.to_vec(), order.clone());
            (folder.is_whole, folder.is_cut) = (false, is_cut);
            self.tell(number, Ok(folder));
        };
        tell_so_far(&entries);
        // However slow it is, it answers.
        let count = entries.len();
        let mut go_on = || {
            tell_count(count);
            self.runs.goes_on(id)
        };
        listing::read_facts(path, &mut entries, Part::Near, &mut go_on)?;
        let has = |part: Part| entries.iter().any(|entry| part.has(entry));
        if has(Part::Near) && (has(Part::Far) || is_brief) {
            tell_so_far(&entries);
        }
        if is_brief {
            let _ = self.tx.send(Msg::Stuck(number));
            return None;
        }
        listing::read_facts(path, &mut entries, Part::Far, go_on)?;
        let mut folder = Folder::new(entries, order.clone());
        folder.is_cut = is_cut;
        folder.free = listing::free(path);
        let watch = watch.ok().map(|mut watch| {
            watch.was_read_in(start.elapsed());
            watch
        });
        folder.is_watched = watch.is_some() && !listing::is_shared(path);
        // Before it is told of: the answer releases the brake.
        let watch = watch.filter(|watch| self.runs.watches(number, &watch.brake()));
        self.tell(number, Ok(folder));
        watch
    }

    /// Tell of what changes in the folder at `path`, until nobody wants to know.
    fn follow(&self, id: u64, number: u64, path: &Path, mut watch: Watch) {
        while let Some(news) = watch.wait() {
            if !self.runs.looks_again(id, number, path) {
                return;
            }
            let changes = match news {
                News::Asked if watch.is_at(path) => {
                    if !self.runs.rests(id) {
                        return;
                    }
                    // Nothing is told of that is to be seen first.
                    watch.brake().release();
                    continue;
                }
                News::Names(names, renamed) if watch.is_at(path) => {
                    let go_on = || self.runs.goes_on(id);
                    listing::read_again(path, names, go_on).map(|entries| {
                        Some(Arc::new(Changes {
                            entries,
                            renamed,
                            free: listing::free(path),
                        }))
                    })
                }
                _ => Some(None),
            };
            if !self.runs.rests(id) {
                return;
            }
            let Some(changes) = changes else {
                return;
            };
            let now = Zoned::now();
            let msg = Msg::Changed {
                number,
                changes,
                now,
            };
            if self.tx.send(msg).is_err() {
                return;
            }
        }
    }

    fn tell(&self, number: u64, result: Result<Folder, Failure>) {
        let _ = self.tx.send(Msg::Listed {
            number,
            result: result.map(Arc::new),
            now: Zoned::now(),
        });
    }
}

/// Folders to be arranged, each by its number.
type Sorts = Sender<(u64, Arc<Folder>, Order, Option<Arc<Changes>>)>;

/// Arrange what is asked for, one at a time. It ends with the sender.
fn sorts(tx: InboxSender<Msg>) -> std::io::Result<Sorts> {
    let (ask, asked) = channel();
    let work = move || {
        while let Some((number, folder, order, changes)) = last(&asked) {
            let (folder, changes): (Arc<Folder>, Option<Arc<Changes>>) = (folder, changes);
            let folder = Arc::new(folder.arranged(order, changes.as_deref()));
            let _ = tx.send(Msg::Arranged { number, folder });
            heap::closed();
        }
    };
    let thread = std::thread::Builder::new().name("files-sort".into());
    thread.spawn(work)?;
    Ok(ask)
}

/// Wait for something to do. If more is asked for meanwhile, only the last of it is done.
pub(crate) fn last<T>(asked: &Receiver<T>) -> Option<T> {
    let first = asked.recv().ok()?;
    Some(asked.try_iter().last().unwrap_or(first))
}

/// What was last said of how much there is, and when.
struct Told {
    count: usize,
    at: Instant,
}

impl Told {
    fn at(at: Instant) -> Self {
        Self { count: 0, at }
    }

    /// Whether `count` is to be told: it is another step, or nothing was said for a while.
    fn is_due(&mut self, count: usize, now: Instant) -> bool {
        let is_step = count.is_multiple_of(STEP) && count != self.count;
        let is_due = is_step || now.duration_since(self.at) >= OFTEN;
        if is_due {
            *self = Self { count, at: now };
        }
        is_due
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::listing::{By, Sorting, What};
    use icedtea_ui::view::Inbox;

    /// One place that does not answer takes one thread, and no other place is refused for it.
    // Mutation checks: start one with each request; count those of all places together; take one
    // that has the names of its folder for one that answers nothing.
    #[test]
    fn a_place_that_hangs_is_waited_for_once() {
        let runs = Runs::default();
        let (dead, start) = (Path::new("/net/dead"), Instant::now());
        let Start::Thread(hung) = runs.start(1, dead, start) else {
            panic!("a thread");
        };
        assert_eq!(
            runs.next(hung),
            Some(Round {
                number: 1,
                is_brief: false
            })
        );
        let late = Instant::now() + PATIENCE;
        for number in 2..100 {
            let taken = runs.start(number, dead, late);
            assert_eq!(taken, Start::Taken { is_stuck: true });
        }
        let below = runs.start(100, Path::new("/net/dead/below"), late);
        assert!(matches!(below, Start::Refused(_)), "{below:?}");
        assert_eq!(runs.all().runs.len(), 1);
        let home = runs.start(101, Path::new("/home"), late);
        assert!(matches!(home, Start::Thread(_)), "{home:?}");
        // It answers, but one is elsewhere.
        assert!(!runs.goes_on(hung));
        assert_eq!(runs.next(hung), None);
        assert!(matches!(runs.start(102, dead, late), Start::Thread(_)));
    }

    /// With a link that hangs its folder can be looked at again, and all of it comes once the link
    /// answers.
    // Mutation checks: refuse the folder; have the second thread follow the link too.
    #[test]
    fn a_folder_with_a_link_that_hangs_is_there_again() {
        let runs = Runs::default();
        let (home, start) = (Path::new("/home/me"), Instant::now());
        let thread = |start| match start {
            Start::Thread(id) => id,
            other => panic!("{other:?}"),
        };
        let hung = thread(runs.start(1, home, start));
        runs.next(hung);
        runs.has_names(hung);
        let late = Instant::now() + PATIENCE;
        thread(runs.start(2, &home.join("Documents"), late));
        let brief = thread(runs.start(3, home, late));
        let round = |number, is_brief| Some(Round { number, is_brief });
        assert_eq!(runs.next(brief), round(3, true));
        assert_eq!(runs.next(brief), None);
        assert!(!runs.goes_on(hung), "what it has is old");
        assert_eq!(runs.next(hung), round(3, false));
        assert!(runs.goes_on(hung));
        assert_eq!(runs.next(hung), None);
    }

    /// The window hears of each step once, and that there is still somebody, also if the number stays
    /// the same: once the names are there it is all of them each time.
    // Mutation checks: tell of each multiple; do not mind the time.
    #[test]
    fn a_number_is_told_once() {
        let start = Instant::now();
        let mut told = Told::at(start);
        let counts = [0, 0, 1, STEP, STEP, STEP, STEP + 1, 2 * STEP];
        let due = counts.map(|count| told.is_due(count, start));
        assert_eq!(due, [false, false, false, true, false, false, false, true]);
        assert!(told.is_due(2 * STEP, start + OFTEN));
        assert!(!told.is_due(2 * STEP, start + OFTEN));
    }

    /// One that was to have only the names has all of it, if the link has answered since.
    // Mutation check: leave it as it was.
    #[test]
    fn all_of_a_folder_comes_once_its_link_has_answered() {
        let runs = Runs::default();
        let (home, start) = (Path::new("/home/me"), Instant::now());
        let Start::Thread(hung) = runs.start(1, home, start) else {
            panic!("a thread");
        };
        runs.next(hung);
        runs.has_names(hung);
        let late = Instant::now() + PATIENCE;
        let Start::Thread(brief) = runs.start(2, home, late) else {
            panic!("a thread");
        };
        assert!(runs.next(brief).is_some_and(|round| round.is_brief));
        runs.goes_on(hung);
        let again = runs.start(3, home, Instant::now());
        assert_eq!(again, Start::Taken { is_stuck: false });
        assert!(runs.next(brief).is_some_and(|round| !round.is_brief));
    }

    /// However often a slow folder is asked for, few threads read it.
    // Mutation check: do not count them.
    #[test]
    fn one_folder_has_few_threads() {
        let (runs, now) = (Runs::default(), Instant::now());
        for number in 0..50 {
            runs.start(number, Path::new("/slow"), now);
        }
        let all = runs.all();
        assert_eq!(all.runs.len(), MOST_OF_ONE);
        assert_eq!(all.runs.last().map(|run| run.number), Some(49));
    }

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
            worker.list(1, dir.path().to_path_buf(), Sorting::by(by).into(), None);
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

    /// Of many orders in a row only the last one is made, after the one in hand.
    // Mutation check: make each of them.
    #[test]
    fn only_the_last_order_is_made() {
        let (inbox, tx) = Inbox::new().expect("an inbox");
        let worker = Worker::new(tx);
        let entry = |at: u64| crate::listing::tests::entry(&at.to_string(), What::File, at, 0);
        let folder = Arc::new(Folder::new(
            (0..50_000).map(entry).collect(),
            Sorting::default(),
        ));
        for number in 1..=30 {
            worker.arrange(
                number,
                Arc::clone(&folder),
                Sorting::by(By::Size).into(),
                None,
            );
        }
        let (mut made, start) = (Vec::new(), Instant::now());
        while made.last() != Some(&30) {
            assert!(start.elapsed() < Duration::from_secs(60), "{made:?}");
            match inbox.try_recv() {
                Some(Msg::Arranged { number, .. }) => made.push(number),
                _ => std::thread::sleep(Duration::from_millis(1)),
            }
        }
        assert!(made.len() < 30, "{made:?}");
    }

    fn hears(inbox: &Inbox<Msg>, number: u64) -> Option<Arc<Changes>> {
        let start = Instant::now();
        loop {
            assert!(start.elapsed() < Duration::from_secs(60), "nothing is told");
            match inbox.try_recv() {
                Some(Msg::Changed {
                    number: of,
                    changes,
                    ..
                }) => {
                    assert_eq!(of, number);
                    return changes;
                }
                _ => std::thread::sleep(Duration::from_millis(1)),
            }
        }
    }

    /// What changes in the folder that is shown is told of, once what was told before was seen, and
    /// of no other folder.
    // Mutation checks: watch it only after it was read; go on without having been told to; go on
    // with the folder before.
    #[test]
    fn the_folder_that_is_shown_is_watched() {
        let dir = tempfile::tempdir().expect("a directory");
        let (one, other) = (dir.path().join("one"), dir.path().join("other"));
        for folder in [&one, &other] {
            std::fs::create_dir(folder).expect("made");
        }
        let (inbox, tx) = Inbox::new().expect("an inbox");
        let worker = Worker::new(tx);
        worker.list(1, one.clone(), Order::default(), None);
        assert!(told(&inbox).last().expect("read").is_watched);
        std::fs::write(one.join("a"), "123").expect("written");
        std::thread::sleep(Duration::from_millis(300));
        assert!(inbox.try_recv().is_none(), "the folder was not seen yet");
        worker.go_on();
        let changes = hears(&inbox, 1).expect("few");
        let a = changes.entries[std::ffi::OsStr::new("a")].as_ref();
        assert_eq!(a.and_then(Entry::bytes), Some(3));
        assert!(changes.free.is_some());

        worker.list(2, other.clone(), Order::default(), None);
        told(&inbox);
        worker.go_on();
        std::fs::write(one.join("b"), "").expect("written");
        std::fs::write(other.join("c"), "").expect("written");
        let changes = hears(&inbox, 2).expect("few");
        let names: Vec<_> = changes.entries.keys().collect();
        assert_eq!(names, [&Arc::from(std::ffi::OsStr::new("c"))]);

        worker.go_on();
        std::fs::remove_dir_all(&other).expect("removed");
        // It may go in two steps.
        while hears(&inbox, 2).is_some() {
            worker.go_on();
        }
    }

    /// Nobody tells of another folder at the same path. Who asks hears of it, and of nothing if it
    /// is the same; what changes is told of as before.
    // Mutation checks: do not ask; have it read again in any case; go on with the brake on.
    #[test]
    fn another_folder_at_the_path_is_read() {
        let dir = tempfile::tempdir().expect("a directory");
        let (above, folder) = (dir.path().join("above"), dir.path().join("above/it"));
        std::fs::create_dir_all(&folder).expect("made");
        let (inbox, tx) = Inbox::new().expect("an inbox");
        let worker = Worker::new(tx);
        worker.list(1, folder.clone(), Order::default(), None);
        told(&inbox);
        worker.go_on();
        let is_silent = || {
            std::thread::sleep(Duration::from_millis(300));
            inbox.try_recv().is_none()
        };
        worker.look_again();
        assert!(is_silent(), "it is the same");
        std::fs::write(folder.join("a"), "").expect("written");
        assert!(hears(&inbox, 1).is_some(), "the brake is off");
        worker.go_on();
        std::fs::rename(&above, dir.path().join("other")).expect("renamed");
        std::fs::create_dir_all(&folder).expect("made");
        assert!(is_silent(), "nobody tells of that");
        worker.look_again();
        assert!(hears(&inbox, 1).is_none(), "all of it is to be read");
    }

    /// Going in and out of folders leaves nothing behind, and neither does a window that closes.
    // Mutation checks: do not end the watch with the next folder; do not with the window.
    #[test]
    fn no_watch_is_left_behind() {
        let dir = tempfile::tempdir().expect("a directory");
        let (inbox, tx) = Inbox::new().expect("an inbox");
        let worker = Worker::new(tx);
        let mut brakes = Vec::new();
        for number in 1..20 {
            worker.list(number, dir.path().to_path_buf(), Order::default(), None);
            told(&inbox);
            let watched = worker.reader.runs.all().watched.clone();
            brakes.push(Arc::downgrade(&watched.expect("watched")));
        }
        let left = |most: usize| {
            let start = Instant::now();
            while brakes
                .iter()
                .filter(|brake| brake.strong_count() > 0)
                .count()
                > most
            {
                assert!(
                    start.elapsed() < Duration::from_secs(60),
                    "more than {most}"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        left(1);
        assert!(brakes.last().is_some_and(|brake| brake.strong_count() > 0));
        drop(worker);
        left(0);
    }

    /// A thread that hangs while it asks about what has changed is one that others know of.
    // Mutation checks: do not have it known; have it known for good.
    #[test]
    fn a_watched_folder_that_hangs_is_known() {
        let (runs, home) = (Runs::default(), Path::new("/home/me"));
        let Start::Thread(id) = runs.start(1, home, Instant::now()) else {
            panic!("a thread");
        };
        assert!(runs.next(id).is_some() && runs.rests(id));
        assert!(runs.all().runs.is_empty());
        assert!(runs.looks_again(id, 1, home) && runs.rests(id));
        assert!(runs.looks_again(id, 1, home));
        let late = Instant::now() + PATIENCE;
        let again = runs.start(2, home, late);
        assert!(
            matches!(again, Start::Thread(_)),
            "its names can be had: {again:?}"
        );
        // It is to begin anew instead of telling of what it found.
        assert!(!runs.goes_on(id) && !runs.rests(id));
        assert!(runs.next(id).is_some_and(|round| round.number == 2));
        assert!(!runs.looks_again(id, 1, home), "nobody wants it");
    }
}
