//! The icons this program has, and the threads that have helpers draw them.
//!
//! Whoever paints looks here ([`look`]) and goes on with what there is: it
//! neither waits nor touches the disk. What is not here is noted, and drawn by
//! a [helper](crate::helper) that a thread of this module waits for. Then
//! everyone who looked for it [is told](Listener).
//!
//! A helper that ran to its end has the last word on an icon. One that did not
//! (it was late, or hit a limit, or never started) says nothing about it: the
//! icon is tried again, a few times, by itself. See [`TRIES`].

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use crate::helper::{self, Drawing, End, Helper, Job, MAX_SIZES, Piece};
use crate::picture::Picture;

/// How long a helper has each time an icon is tried, and how long the pause is
/// before the next. After the last there is no next: the icon cannot be drawn,
/// or not without more than a helper may use.
///
/// The first is short, so that a file that hangs holds up the others for no longer. That is too
/// short for a disk that is busy or has not read any of this yet, as after an update. The next
/// one, which has the time and does not take it from the others, comes at once then: nothing is
/// shown in the meantime.
const TRIES: [(Duration, Duration); 5] = [
    (Duration::from_millis(500), Duration::from_millis(100)),
    (Duration::from_secs(2), Duration::from_secs(1)),
    (Duration::from_secs(2), Duration::from_secs(5)),
    (Duration::from_secs(4), Duration::from_secs(25)),
    (Duration::from_secs(8), Duration::ZERO),
];

/// The least time between two looks at an icon that may have changed.
const RECHECK: Duration = Duration::from_secs(1);

/// The same for one that was given up.
const RECHECK_GIVEN_UP: Duration = Duration::from_secs(60);

/// The most helpers at once. Half of [those there may be](most_at_once) may be busy with icons
/// that were tried before, and the others with a second try if nothing else is to be done.
const MAX_AT_ONCE: usize = 8;

fn most_at_once() -> usize {
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    cores.clamp(2, MAX_AT_ONCE)
}

/// The most bytes of pixels kept, but for those in use: the icons of a thousand
/// apps, at every size the shell shows them.
const MAX_KEPT: usize = 32 * 1024 * 1024;

/// The most icons remembered, but for those in use.
const MAX_ICONS: usize = 16 * 1024;

/// How long after someone looked for it an icon counts as in use.
const IN_USE: Duration = Duration::from_secs(10);

/// Logical pixels and the output's scale.
pub(crate) type Size = (u32, u32);

/// What an icon is looked for by.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Icon {
    /// An absolute path, or a name of the user's theme.
    pub icon: OsString,
    /// Whether it has the palette's colours whatever it is called.
    pub symbolic: bool,
}

/// What there is of an icon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Look {
    /// It, at the size asked for or else the largest there is.
    Picture(Picture),
    /// Nothing yet; it is being drawn for the first time.
    Soon,
    /// Nothing yet, and it was tried before.
    Late,
    /// It is not there, or cannot be drawn.
    Nothing,
}

/// Someone to tell that an icon they looked for is another now.
pub(crate) struct Listener(pub Box<dyn Fn() + Send + Sync>);

/// What is known of an icon at one size.
#[derive(Debug)]
struct Answer {
    /// The version of the file it is from.
    version: u64,
    /// The [`Entry::epoch`] it is from: a later one may have another.
    epoch: u64,
    found: Found,
}

#[derive(Debug)]
enum Found {
    Nothing,
    Picture(Picture),
    /// A picture that was thrown away to make room.
    Dropped,
}

impl Found {
    fn picture(&self) -> Option<&Picture> {
        match self {
            Found::Picture(picture) => Some(picture),
            Found::Nothing | Found::Dropped => None,
        }
    }
}

/// One icon.
struct Entry {
    answers: HashMap<Size, Answer>,
    /// The sizes to have drawn, or looked at again.
    wanted: Vec<Size>,
    /// Goes up when what is known may be out of date.
    epoch: u64,
    /// Whether a helper is at it.
    busy: bool,
    /// Whether it was to be painted, and there was nothing to paint, since a helper had the last
    /// word on it.
    is_missed: bool,
    /// How often in a row a helper did not get to its end.
    tries: usize,
    /// Whether that was as often as it may be.
    given_up: bool,
    /// When it may be tried.
    due: Instant,
    /// When a helper was last done with it.
    checked: Instant,
    /// When someone last looked for it.
    used: Instant,
    listeners: Vec<Weak<Listener>>,
}

/// What a helper is to do for an icon.
struct Task {
    icon: Icon,
    sizes: Vec<Size>,
    known: Vec<u64>,
    epoch: u64,
    patience: Duration,
    again: bool,
}

/// What a thread is to do next.
enum Next {
    Draw(Task),
    /// Nothing before then.
    Wait(Instant),
    Nothing,
}

#[derive(Default)]
struct Table {
    icons: HashMap<Icon, Entry>,
    /// How many bytes the pictures are.
    bytes: usize,
    /// How many threads there are, and how many of them have an icon that
    /// was tried before.
    threads: usize,
    retrying: usize,
    /// Until when one waits for an icon to be due.
    sleeping: Option<Instant>,
}

static TABLE: LazyLock<Mutex<Table>> = LazyLock::new(Mutex::default);

/// Tells the sleeping thread that there is something to do.
static WORK: Condvar = Condvar::new();

fn table() -> MutexGuard<'static, Table> {
    TABLE.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Entry {
    fn new(now: Instant) -> Entry {
        Entry {
            answers: HashMap::new(),
            wanted: Vec::new(),
            epoch: 0,
            busy: false,
            is_missed: false,
            tries: 0,
            given_up: false,
            due: now,
            checked: now,
            used: now,
            listeners: Vec::new(),
        }
    }

    /// Have it drawn at `size`, unless what there is will do; for who needs the
    /// `pixels`, that is only a picture that was not dropped.
    fn want(&mut self, size: Size, pixels: bool) {
        let known = self.answers.get(&size).is_some_and(|answer| {
            answer.epoch == self.epoch && !(pixels && matches!(answer.found, Found::Dropped))
        });
        if !known && !self.wanted.contains(&size) {
            self.wanted.push(size);
        }
    }

    /// The picture for `size`, or the largest of the others.
    fn picture(&self, size: Size) -> Option<&Picture> {
        let exact = self.answers.get(&size).and_then(|at| at.found.picture());
        exact.or_else(|| {
            let all = self.answers.values().filter_map(|at| at.found.picture());
            all.max_by_key(|picture| picture.side())
        })
    }

    /// One that was given up gets one try, if it is long enough ago. Returns whether it does.
    fn try_once_more(&mut self, now: Instant) -> bool {
        let since = now.saturating_duration_since(self.checked);
        let is_due = self.given_up && !self.busy && self.wanted.is_empty();
        if !is_due || since < RECHECK_GIVEN_UP {
            return false;
        }
        self.epoch += 1;
        self.tries = TRIES.len() - 1;
        self.due = now;
        true
    }

    /// What to say of it while there is no picture.
    fn without(&self) -> Look {
        match (self.wanted.is_empty() && !self.busy, self.tries) {
            (true, _) => Look::Nothing,
            (false, 0) => Look::Soon,
            (false, _) => Look::Late,
        }
    }

    fn listen(&mut self, listener: Option<&Arc<Listener>>) {
        let Some(listener) = listener else {
            return;
        };
        let new = Arc::downgrade(listener);
        if !self.listeners.iter().any(|old| old.ptr_eq(&new)) {
            self.listeners.retain(|old| old.strong_count() > 0);
            self.listeners.push(new);
        }
    }

    fn is_in_use(&self, now: Instant) -> bool {
        self.busy || now.saturating_duration_since(self.used) < IN_USE
    }

    /// Take in what a helper made of `task`. Returns whether anything is
    /// another now to who looks for it, and by how much the pixels grew.
    fn take(&mut self, task: &Task, drawing: Drawing, now: Instant) -> (bool, isize) {
        let (mut news, mut grown) = (false, 0);
        self.busy = false;
        self.checked = now;
        // What was asked after `task` was started is asked again.
        news |= self.epoch != task.epoch;
        let done = drawing.end == End::Finished;
        if self.answers.len() >= MAX_SIZES * 2 {
            let old = self
                .answers
                .extract_if(|size, _| !task.sizes.contains(size));
            let old = old.filter_map(|(_, old)| Some(old.found.picture()?.bytes().len() as isize));
            grown -= old.sum::<isize>();
        }
        let mut pieces = drawing.pieces.into_iter();
        for size in &task.sizes {
            let (version, found) = match pieces.next() {
                Some(Piece::Same) => match self.answers.get_mut(size) {
                    Some(answer) => {
                        answer.epoch = task.epoch;
                        self.wanted.retain(|wanted| wanted != size);
                        continue;
                    }
                    None => (0, Found::Nothing),
                },
                Some(Piece::Picture { version, picture }) => (version, Found::Picture(picture)),
                Some(Piece::Nothing { version }) => (version, Found::Nothing),
                None if done => (0, Found::Nothing),
                None => continue,
            };
            self.wanted.retain(|wanted| wanted != size);
            grown += found.picture().map_or(0, |new| new.bytes().len() as isize);
            let answer = Answer {
                version,
                epoch: task.epoch,
                found,
            };
            news |= match self.answers.get(size).map(|old| &old.found) {
                // One that was dropped could be drawn again, until now.
                Some(old) => {
                    matches!(old, Found::Dropped) || old.picture() != answer.found.picture()
                }
                None => true,
            };
            let old = self.answers.insert(*size, answer);
            let old = old.as_ref().and_then(|old| old.found.picture());
            grown -= old.map_or(0, |old| old.bytes().len() as isize);
        }
        if done {
            self.is_missed = false;
            (self.tries, self.given_up) = (0, false);
            return (news, grown);
        }
        // One that is stuck would only get more of the kind.
        let tried = if matches!(drawing.end, End::Stuck(_)) {
            TRIES.len()
        } else {
            self.tries + 1
        };
        // To whoever looked for it, it goes from `Soon` to `Late`.
        news |= self.tries == 0;
        if let Some((_, pause)) = TRIES.get(tried - 1).filter(|_| tried < TRIES.len()) {
            self.tries = tried;
            self.due = now + *pause;
            return (news, grown);
        }
        tracing::debug!(icon = %task.icon.icon.display(), "an icon was given up");
        self.is_missed = false;
        (self.tries, self.given_up) = (0, true);
        for size in std::mem::take(&mut self.wanted) {
            // The picture there was is better than none.
            let answer = self.answers.entry(size).or_insert(Answer {
                version: 0,
                epoch: 0,
                found: Found::Nothing,
            });
            answer.epoch = self.epoch;
            // Or it would be wanted again at once.
            if matches!(answer.found, Found::Dropped) {
                answer.found = Found::Nothing;
            }
        }
        (true, grown)
    }
}

impl Table {
    /// The entry of `icon`, which someone looks for now.
    fn entry(&mut self, icon: &Icon, listener: Option<&Arc<Listener>>) -> &mut Entry {
        let now = Instant::now();
        if !self.icons.contains_key(icon) {
            if self.icons.len() >= MAX_ICONS {
                self.icons.retain(|_, entry| entry.is_in_use(now));
                self.bytes = self
                    .icons
                    .values()
                    .flat_map(|entry| entry.answers.values())
                    .filter_map(|answer| answer.found.picture())
                    .map(|picture| picture.bytes().len())
                    .sum();
            }
            self.icons.insert(icon.clone(), Entry::new(now));
        }
        let entry = self.icons.get_mut(icon).expect("just inserted");
        entry.used = now;
        // Not every program has someone who calls `recheck`, and a disk that hung does not for ever.
        entry.try_once_more(now);
        entry.listen(listener);
        entry
    }

    /// The next icon to have drawn: a hole on the screen goes first, and of those one that was
    /// never tried. Else a menu has to wait for its own icons until those of all apps are drawn,
    /// which are asked for as it opens.
    fn next(&mut self, most: usize) -> Next {
        let now = Instant::now();
        let idle = |entry: &Entry| !entry.busy && !entry.wanted.is_empty();
        let is_untried = |entry: &Entry| idle(entry) && entry.tries == 0;
        // A helper with nothing else to do may as well try a second time. Not a third: its
        // file most likely hangs, and what is asked for in the meantime would find all of them stuck.
        let most_tries = match self.retrying < most / 2 {
            true => TRIES.len(),
            false if self.icons.values().any(is_untried) => 0,
            false => 1,
        };
        let ready = self
            .icons
            .iter_mut()
            .filter(|(_, entry)| idle(entry) && entry.due <= now)
            .filter(|(_, entry)| entry.tries <= most_tries)
            .min_by_key(|(_, entry)| (!entry.is_missed, entry.tries, entry.due));
        if let Some((icon, entry)) = ready {
            entry.busy = true;
            let sizes: Vec<Size> = entry.wanted.iter().copied().take(MAX_SIZES).collect();
            let known = sizes.iter().map(|size| match entry.answers.get(size) {
                Some(answer) if !matches!(answer.found, Found::Dropped) => answer.version,
                _ => 0,
            });
            let again = entry.tries > 0;
            self.retrying += usize::from(again);
            return Next::Draw(Task {
                icon: icon.clone(),
                known: known.collect(),
                sizes,
                epoch: entry.epoch,
                patience: TRIES[entry.tries].0,
                again,
            });
        }
        // What is due and was not picked is for who has the retries now.
        let later = self.icons.values().filter(|entry| idle(entry));
        let later = later.map(|entry| entry.due).filter(|due| *due > now);
        later.min().map_or(Next::Nothing, Next::Wait)
    }

    /// Throw away the pictures that were not used for longest, until those that
    /// are left are half of what may be kept.
    fn make_room(&mut self) {
        if self.bytes <= MAX_KEPT {
            return;
        }
        let now = Instant::now();
        let unused = self.icons.values_mut();
        let mut unused: Vec<&mut Entry> = unused.filter(|entry| !entry.is_in_use(now)).collect();
        unused.sort_by_key(|entry| entry.used);
        for entry in unused {
            if self.bytes <= MAX_KEPT / 2 {
                return;
            }
            for answer in entry.answers.values_mut() {
                if let Some(picture) = answer.found.picture() {
                    self.bytes -= picture.bytes().len();
                    answer.found = Found::Dropped;
                }
            }
        }
    }
}

/// What there is of `icon` for `size`. `listener` hears when that changes.
pub(crate) fn look(icon: &Icon, size: Size, listener: Option<&Arc<Listener>>) -> Look {
    let mut table = table();
    let entry = table.entry(icon, listener);
    entry.want(size, true);
    let look = match (entry.picture(size), entry.answers.get(&size)) {
        (Some(picture), _) => Look::Picture(picture.clone()),
        // Also while it is looked at again.
        (None, Some(answer)) if matches!(answer.found, Found::Nothing) => Look::Nothing,
        (None, _) => {
            entry.is_missed = true;
            entry.without()
        }
    };
    see_to(table, icon);
    look
}

/// Whether `icon` can be drawn, and have it drawn at `sizes`: `Ok` is the
/// answer, `Err` that there is none yet, but [`Look::Soon`] or [`Look::Late`].
pub(crate) fn can_be_drawn(
    icon: &Icon,
    sizes: &[Size],
    listener: Option<&Arc<Listener>>,
) -> Result<bool, Look> {
    let mut table = table();
    let entry = table.entry(icon, listener);
    for size in sizes {
        entry.want(*size, false);
    }
    let found = |answer: &Answer| !matches!(answer.found, Found::Nothing);
    let any = entry.answers.values().any(found);
    // With one size drawn and the rest on its way, it is worth waiting for.
    let all = sizes.iter().all(|size| entry.answers.contains_key(size));
    let answer = if any && (all || entry.tries > 0) {
        Ok(true)
    } else {
        match entry.without() {
            Look::Nothing => Ok(any),
            _ if all => Ok(any),
            look => Err(look),
        }
    };
    see_to(table, icon);
    answer
}

/// Whether there is a last word on each icon that was looked for: it is drawn, or will not be.
/// Whoever looked for one may not have heard of that yet.
#[must_use]
pub fn all_drawn() -> bool {
    // What a helper is at is wanted until it is done.
    table().icons.values().all(|entry| entry.wanted.is_empty())
}

/// Everything may be another by now: look at each icon again when it is next
/// used. Until then what there is stays.
pub(crate) fn expire() {
    for entry in table().icons.values_mut() {
        entry.epoch += 1;
        entry.given_up = false;
        entry.tries = 0;
        entry.due = Instant::now();
    }
}

/// [`expire`], and have everyone who shows an icon look at once.
pub(crate) fn expire_and_tell() {
    expire();
    let mut told: Vec<Arc<Listener>> = Vec::new();
    for entry in table().icons.values() {
        for listener in entry.listeners.iter().filter_map(Weak::upgrade) {
            if !told.iter().any(|had| Arc::ptr_eq(had, &listener)) {
                told.push(listener);
            }
        }
    }
    for listener in told {
        (listener.0)();
    }
}

/// The same for the icons that may be another though no theme changed: those
/// named by their file, and those that were given up, which get one try.
pub(crate) fn recheck() {
    let now = Instant::now();
    for (icon, entry) in &mut table().icons {
        let since = now.saturating_duration_since(entry.checked);
        if entry.busy || !entry.wanted.is_empty() {
            continue;
        }
        if entry.try_once_more(now) {
            continue;
        }
        if !entry.given_up && is_path(&icon.icon) && since >= RECHECK {
            entry.epoch += 1;
            entry.due = now;
        }
    }
}

/// Whether `icon` is a file, and not a name.
pub(crate) fn is_path(icon: &OsStr) -> bool {
    Path::new(icon).is_absolute()
}

/// See that somebody has `icon` drawn, if it is to be.
fn see_to(mut table: MutexGuard<'static, Table>, icon: &Icon) {
    let entry = &table.icons[icon];
    if entry.wanted.is_empty() || entry.busy {
        return;
    }
    if table.sleeping.take().is_some() {
        WORK.notify_one();
        return;
    }
    // One that sleeps later finds it by itself.
    if table.threads >= most_at_once() {
        return;
    }
    let Some(helper) = helper::installed() else {
        return;
    };
    table.threads += 1;
    drop(table);
    let thread = std::thread::Builder::new().name("icons".into());
    if let Err(err) = thread.spawn(move || work(helper)) {
        tracing::warn!(%err, "no thread to have icons drawn");
        self::table().threads -= 1;
    }
}

/// Have helpers draw what is wanted until nothing is.
fn work(helper: &Helper) {
    let mut table = table();
    loop {
        match table.next(most_at_once()) {
            Next::Draw(task) => {
                drop(table);
                let told = draw(helper, &task);
                for listener in told {
                    (listener.0)();
                }
                table = self::table();
            }
            // One is enough to wait.
            Next::Wait(due) if table.sleeping.is_none() => {
                table.sleeping = Some(due);
                let left = due.saturating_duration_since(Instant::now());
                // Until then, or until `see_to` says that it no longer sleeps.
                let woken = WORK.wait_timeout_while(table, left, |table| table.sleeping.is_some());
                (table, _) = woken.unwrap_or_else(PoisonError::into_inner);
                table.sleeping = None;
            }
            next => {
                // That one may have lain down for longer.
                if let Next::Wait(due) = next
                    && table.sleeping.is_some_and(|until| due < until)
                {
                    table.sleeping = None;
                    WORK.notify_one();
                }
                table.threads -= 1;
                return;
            }
        }
    }
}

/// Have `task` done. Returns who is to hear of it.
fn draw(helper: &Helper, task: &Task) -> Vec<Arc<Listener>> {
    let job = Job {
        icon: task.icon.icon.clone(),
        symbolic: task.icon.symbolic,
        sizes: task.sizes.clone(),
        known: task.known.clone(),
    };
    let drawing = helper.draw(&job, Instant::now() + task.patience);
    let mut table = table();
    table.retrying -= usize::from(task.again);
    let Some(entry) = table.icons.get_mut(&task.icon) else {
        return Vec::new();
    };
    let (news, grown) = entry.take(task, drawing, Instant::now());
    let told = if news {
        entry.listeners.iter().filter_map(Weak::upgrade).collect()
    } else {
        Vec::new()
    };
    table.bytes = table.bytes.saturating_add_signed(grown);
    table.make_room();
    told
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: Size = (2, 1);

    fn drawing(pieces: Vec<Piece>, end: End) -> Drawing {
        Drawing { pieces, end }
    }

    fn picture(version: u64) -> Piece {
        let picture = Picture::new(2, false, vec![1; 16]).expect("two a side");
        Piece::Picture { version, picture }
    }

    /// Have an entry do its next task, whenever that is due.
    fn run(entry: &mut Entry, drawing: Drawing) -> (bool, isize) {
        entry.busy = true;
        let task = Task {
            icon: Icon {
                icon: "x".into(),
                symbolic: false,
            },
            known: vec![0; entry.wanted.len()],
            sizes: entry.wanted.clone(),
            epoch: entry.epoch,
            patience: Duration::ZERO,
            again: false,
        };
        assert!(!task.sizes.is_empty(), "nothing to do");
        entry.take(&task, drawing, Instant::now())
    }

    /// An icon that a helper never gets done with is given up, and each time
    /// waits longer until then.
    // Mutation check: leave out the end of `TRIES`, or count from anew when
    // it is looked for in between.
    #[test]
    fn a_retry_ends() {
        let mut entry = Entry::new(Instant::now());
        let mut pauses = Vec::new();
        for _ in 1..TRIES.len() {
            entry.want(SIZE, true);
            let before = Instant::now();
            assert!(!entry.given_up);
            run(&mut entry, drawing(vec![], End::Cut));
            assert_eq!(entry.without(), Look::Late);
            pauses.push((entry.due - before).as_millis() / 100);
        }
        assert_eq!(pauses, [1, 10, 50, 250]);
        assert!(run(&mut entry, drawing(vec![], End::Cut)).0, "news");
        assert_eq!(entry.without(), Look::Nothing);
        entry.want(SIZE, true);
        assert!(entry.wanted.is_empty() && entry.given_up, "that was all");
    }

    /// Nor is one tried for ever that was drawn once, but whose picture was
    /// dropped.
    // Mutation check: leave it `Dropped`.
    #[test]
    fn a_retry_of_a_dropped_picture_ends() {
        let mut entry = Entry::new(Instant::now());
        entry.want(SIZE, true);
        run(&mut entry, drawing(vec![picture(1)], End::Finished));
        entry.answers.get_mut(&SIZE).expect("drawn").found = Found::Dropped;
        entry.want(SIZE, true);
        run(&mut entry, drawing(vec![], End::Stuck(1)));
        entry.want(SIZE, true);
        assert!(entry.wanted.is_empty());
        assert_eq!(entry.without(), Look::Nothing);
    }

    /// That a picture which was dropped is not to be had any more is news: until
    /// then its icon was one that can be drawn.
    // Mutation check: compare the pictures alone.
    #[test]
    fn the_end_of_a_dropped_picture_is_news() {
        let mut entry = Entry::new(Instant::now());
        entry.want(SIZE, true);
        run(&mut entry, drawing(vec![picture(1)], End::Finished));
        entry.answers.get_mut(&SIZE).expect("drawn").found = Found::Dropped;
        for news in [true, false] {
            entry.epoch += 1;
            entry.want(SIZE, true);
            let gone = drawing(vec![Piece::Nothing { version: 2 }], End::Finished);
            assert_eq!(run(&mut entry, gone), (news, 0));
        }
    }

    fn icon(name: &str) -> Icon {
        Icon {
            icon: name.into(),
            symbolic: false,
        }
    }

    /// One of `table` that was asked for `age` milliseconds ago.
    fn add(table: &mut Table, name: &str, is_missed: bool, tries: usize, age: u64) {
        let mut entry = Entry::new(Instant::now() - Duration::from_millis(age));
        entry.want(SIZE, true);
        (entry.is_missed, entry.tries) = (is_missed, tries);
        table.icons.insert(icon(name), entry);
    }

    /// What `most` helpers that never end would be given.
    fn given(table: &mut Table, most: usize) -> Vec<OsString> {
        let tasks = std::iter::from_fn(|| match table.next(most) {
            Next::Draw(task) => Some(task.icon.icon),
            _ => None,
        });
        tasks.collect()
    }

    /// What is missing on the screen is drawn before what somebody asked about, however many and
    /// however long ago.
    // Mutation checks: go by the time alone; by the tries first.
    #[test]
    fn a_hole_on_the_screen_goes_first() {
        let mut table = Table::default();
        add(&mut table, "asked", false, 0, 9);
        add(&mut table, "asked again", false, 1, 8);
        add(&mut table, "missed", true, 0, 1);
        add(&mut table, "missed again", true, 1, 5);
        let all = ["missed", "missed again", "asked", "asked again"];
        assert_eq!(given(&mut table, 8), all);
    }

    /// Half of the helpers there may be are for what was never tried. If there is nothing of that,
    /// they do a second try, but no later one: those take long, and it may come to more.
    // Mutation checks: keep them idle; let them do a second try though something was never tried;
    // or a third one; let as many be tried again on a machine with few cores as on others.
    #[test]
    fn idle_helpers_try_a_second_time() {
        let mut table = Table::default();
        add(&mut table, "third", true, 2, 9);
        add(&mut table, "third too", true, 2, 8);
        assert_eq!(given(&mut table, 2), ["third"]);
        add(&mut table, "second", true, 1, 7);
        add(&mut table, "untried", false, 0, 1);
        assert_eq!(given(&mut table, 2), ["untried", "second"]);
        table.retrying = 0;
        assert_eq!(given(&mut table, 2), ["third too"]);
    }

    /// An icon that is late is still missing. Nobody who shows it says so again.
    // Mutation check: take a helper that was cut off for the last word.
    #[test]
    fn a_hole_is_one_until_the_last_word() {
        for finishes in [true, false] {
            let mut entry = Entry::new(Instant::now());
            entry.is_missed = true;
            entry.want(SIZE, true);
            for _ in 1..TRIES.len() {
                run(&mut entry, drawing(vec![], End::Cut));
                assert!(entry.is_missed);
            }
            let end = if finishes { End::Finished } else { End::Cut };
            run(&mut entry, drawing(vec![], end));
            assert!(!entry.is_missed && entry.given_up != finishes);
        }
    }

    /// One that was given up while the disk hung is tried again for whoever still looks for it, in
    /// a while and once.
    // Mutation checks: do not try again; do so at once, or each time that someone looks.
    #[test]
    fn a_look_gives_one_more_try() {
        let mut table = Table::default();
        let icon = icon("tick");
        let entry = table.entry(&icon, None);
        entry.want(SIZE, true);
        run(entry, drawing(vec![], End::Stuck(1)));
        for (ago, tries) in [(RECHECK_GIVEN_UP / 2, false), (RECHECK_GIVEN_UP, true)] {
            let then = Instant::now().checked_sub(ago).expect("uptime");
            table.icons.get_mut(&icon).expect("it").checked = then;
            for _ in 0..3 {
                let entry = table.entry(&icon, None);
                entry.want(SIZE, true);
                assert_eq!(!entry.wanted.is_empty(), tries, "{ago:?}");
            }
        }
        let entry = table.entry(&icon, None);
        assert_eq!(entry.epoch, 1);
        run(entry, drawing(vec![], End::Cut));
        let entry = table.entry(&icon, None);
        entry.want(SIZE, true);
        assert!(entry.given_up && entry.wanted.is_empty());
    }

    /// A stuck helper is not given company.
    #[test]
    fn a_stuck_icon_is_given_up_at_once() {
        let mut entry = Entry::new(Instant::now());
        entry.want(SIZE, true);
        run(&mut entry, drawing(vec![], End::Stuck(1)));
        assert!(entry.given_up && entry.wanted.is_empty());
    }

    /// What was drawn before a helper was ended counts, and a picture that is
    /// not to be had anew is better than none.
    // Mutation check: put `Nothing` in the place of what there was.
    #[test]
    fn each_size_counts_for_itself() {
        let mut entry = Entry::new(Instant::now());
        entry.want(SIZE, true);
        entry.want((9, 1), true);
        let (news, grown) = run(&mut entry, drawing(vec![picture(1)], End::Cut));
        assert_eq!((news, grown), (true, 16));
        assert_eq!(entry.wanted, [(9, 1)]);
        assert!(entry.picture((9, 1)).is_some(), "the other stands in");
        run(&mut entry, drawing(vec![], End::Finished));
        assert_eq!((entry.tries, entry.wanted.len()), (0, 0));

        entry.epoch += 1;
        entry.want(SIZE, true);
        run(&mut entry, drawing(vec![], End::Stuck(1)));
        assert!(entry.picture(SIZE).is_some());
    }

    /// An icon that may have changed is looked at again once, and is news only
    /// if it did. What was found out before the change does not count.
    // Mutation check: take the entry's epoch for the task's.
    #[test]
    fn a_change_is_noticed_once() {
        let mut entry = Entry::new(Instant::now());
        entry.want(SIZE, true);
        run(&mut entry, drawing(vec![picture(1)], End::Finished));
        entry.want(SIZE, true);
        assert!(entry.wanted.is_empty());
        entry.epoch += 1;
        entry.want(SIZE, true);
        let (news, _) = run(&mut entry, drawing(vec![Piece::Same], End::Finished));
        assert!(!news);
        entry.want(SIZE, true);
        assert!(entry.wanted.is_empty());

        // It changes while a helper is at it.
        for old in [Piece::Same, picture(1)] {
            entry.epoch += 1;
            entry.want(SIZE, true);
            let task = Task {
                icon: Icon {
                    icon: "x".into(),
                    symbolic: false,
                },
                sizes: vec![SIZE],
                known: vec![1],
                epoch: entry.epoch,
                patience: Duration::ZERO,
                again: false,
            };
            entry.epoch += 1;
            let old = drawing(vec![old], End::Finished);
            assert!(entry.take(&task, old, Instant::now()).0, "look again");
            entry.want(SIZE, true);
            assert_eq!(entry.wanted, [SIZE]);
        }
        let gone = drawing(vec![Piece::Nothing { version: 0 }], End::Finished);
        assert_eq!(run(&mut entry, gone), (true, -16));
        assert!(entry.picture(SIZE).is_none());
    }

    /// Room is made of what nobody looks at. That it can be drawn stays known.
    // Mutation check: throw away what is in use, or forget the icon.
    #[test]
    fn a_full_table_drops_the_oldest_pictures() {
        let mut table = Table::default();
        let icon = |n: usize| Icon {
            icon: format!("{n}").into(),
            symbolic: false,
        };
        let long_ago = Instant::now().checked_sub(IN_USE * 2).expect("uptime");
        let large = Picture::new(1024, false, vec![0; 1 << 22]).expect("4 MiB");
        for n in 0..12 {
            let mut entry = Entry::new(long_ago + Duration::from_millis(n as u64));
            if n == 0 {
                entry.used = Instant::now();
            }
            let (version, epoch, found) = (1, 0, Found::Picture(large.clone()));
            let answer = Answer {
                version,
                epoch,
                found,
            };
            entry.answers.insert(SIZE, answer);
            table.icons.insert(icon(n), entry);
            table.bytes += 1 << 22;
        }
        table.make_room();
        assert_eq!(table.bytes, MAX_KEPT / 2);
        for n in 0..12 {
            let entry = table.icons.get_mut(&icon(n)).expect("still known");
            assert_eq!(entry.picture(SIZE).is_some(), n == 0 || n > 8, "{n}");
            entry.want(SIZE, false);
            assert!(entry.wanted.is_empty(), "{n} is known to be there");
            entry.want(SIZE, true);
            assert_eq!(entry.wanted.is_empty(), n == 0 || n > 8, "{n}");
        }
    }

    /// Whoever waits for a later one does not keep an icon from its next try.
    // Mutation check: let a thread that has to wait end while another sleeps
    // for longer.
    #[test]
    fn the_first_icon_to_be_due_wakes_the_sleeper() {
        let nobody = Helper::new("/no/such/program");
        let icon = |name: &str| Icon {
            icon: name.into(),
            symbolic: false,
        };
        let add = |name: &str, after: Duration| {
            let mut entry = Entry::new(Instant::now());
            entry.want(SIZE, true);
            (entry.tries, entry.due) = (1, Instant::now() + after);
            table().icons.insert(icon(name), entry);
        };
        add("later", Duration::from_secs(60));
        table().threads = 2;
        std::thread::scope(|threads| {
            threads.spawn(|| work(&nobody));
            while table().sleeping.is_none() {
                std::thread::sleep(Duration::from_millis(1));
            }
            add("soon", Duration::from_millis(50));
            work(&nobody);
            let end = Instant::now() + Duration::from_secs(20);
            let mut tried = false;
            while !tried && Instant::now() < end {
                tried = table().icons[&icon("soon")].tries > 1;
                std::thread::sleep(Duration::from_millis(1));
            }
            // Let the other thread go, whatever came of it.
            table().icons.clear();
            table().sleeping = None;
            WORK.notify_one();
            assert!(tried);
        });
    }
}
