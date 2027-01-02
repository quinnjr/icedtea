//! What is kept of how the user has the windows: their own places, whether hidden files are shown,
//! and how each folder is. All windows share it. It is in the registry, and no window ever waits
//! for that.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use icedtea_registry::{Registry, RegistryError};
use icedtea_registry_schema::files::{
    Files, FolderView, LONGEST, MOST_BYTES, MOST_FOLDERS, MOST_PLACES,
};

use crate::core::Layout;
use crate::listing::{By, Sorting};
use crate::single::{address_of, folder_of};

/// How long after the registry could not be had it is tried again: at first, and up to when.
const RETRY: (Duration, Duration) = (Duration::from_millis(200), Duration::from_secs(30));

/// The most changes that wait for it.
const MOST_UNSTORED: usize = 2 * MOST_FOLDERS;

/// How one folder is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shows {
    pub layout: Layout,
    pub sorting: Sorting,
}

impl Default for Shows {
    fn default() -> Self {
        Self {
            layout: Layout::Icons,
            sorting: Sorting::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kept {
    /// What the user has added to the places, in that order.
    pub places: Vec<PathBuf>,
    pub has_hidden: bool,
    pub has_panel: bool,
    /// The one that was set last is at the end.
    folders: Vec<(PathBuf, Shows)>,
    /// It was read, and is not just what there is without that.
    pub is_known: bool,
}

impl Default for Kept {
    fn default() -> Self {
        Self::of(Files::default())
    }
}

/// Something that the user has set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    AddPlace(PathBuf),
    RemovePlace(PathBuf),
    Hidden(bool),
    Panel(bool),
    Shows(PathBuf, Shows),
}

impl Kept {
    #[cfg(test)]
    pub(crate) fn known() -> Self {
        let mut kept = Self::of(Files::default());
        kept.is_known = true;
        kept
    }

    fn of(files: Files) -> Self {
        let mut kept = Self {
            places: Vec::new(),
            has_hidden: files.show_hidden,
            has_panel: files.details_panel,
            folders: Vec::new(),
            is_known: false,
        };
        for place in files.places.iter().filter_map(|text| folder_of(text)) {
            kept.change(&Change::AddPlace(place));
        }
        for view in &files.folders {
            if let Some((folder, shows)) = shows_of(view) {
                kept.change(&Change::Shows(folder, shows));
            }
        }
        kept
    }

    fn stored(&self) -> Files {
        let folders = self.folders.iter().map(|(folder, shows)| FolderView {
            folder: address_of(folder),
            layout: word_of(shows.layout).to_owned(),
            sort: word_by(shows.sorting.by).to_owned(),
            is_reversed: shows.sorting.is_reversed,
        });
        Files {
            places: self.places.iter().map(|place| address_of(place)).collect(),
            show_hidden: self.has_hidden,
            details_panel: self.has_panel,
            folders: folders.collect(),
        }
    }

    /// How `folder` is shown: as the nearest one from there upwards that was set.
    #[must_use]
    pub fn shows(&self, folder: &Path) -> Shows {
        let set = |path: &Path| self.folders.iter().find(|(of, _)| of == path);
        let found = folder.ancestors().find_map(set);
        found.map_or_else(Shows::default, |(_, shows)| *shows)
    }

    pub(crate) fn change(&mut self, change: &Change) {
        match change {
            Change::AddPlace(place) => {
                let is_new = !self.places.contains(place) && self.places.len() < MOST_PLACES;
                let others = self.places.iter().map(|place| bytes(place));
                // None goes for it: they are what the user wants to have there.
                let has_room = others.sum::<usize>() + bytes(place) <= MOST_BYTES;
                if is_new && has_room && fits(place) {
                    self.places.push(place.clone());
                }
            }
            Change::RemovePlace(place) => self.places.retain(|of| of != place),
            Change::Hidden(has_hidden) => self.has_hidden = *has_hidden,
            Change::Panel(has_panel) => self.has_panel = *has_panel,
            Change::Shows(folder, shows) => {
                self.folders.retain(|(of, _)| of != folder);
                if fits(folder) {
                    self.folders.push((folder.clone(), *shows));
                }
                let mut room = MOST_BYTES;
                let last = self.folders.iter().rev().take(MOST_FOLDERS);
                let count = last.map_while(|(folder, _)| {
                    room = room.checked_sub(bytes(folder))?;
                    Some(())
                });
                let more = self.folders.len() - count.count();
                self.folders.drain(..more);
            }
        }
    }
}

/// The most that `path` takes as an address.
fn bytes(path: &Path) -> usize {
    "file://".len() + 3 * path.as_os_str().len()
}

fn fits(path: &Path) -> bool {
    address_of(path).len() <= LONGEST
}

fn word_of(layout: Layout) -> &'static str {
    match layout {
        Layout::Icons => "icons",
        Layout::Details => "details",
    }
}

fn word_by(by: By) -> &'static str {
    match by {
        By::Name => "name",
        By::Changed => "changed",
        By::Type => "type",
        By::Size => "size",
    }
}

fn shows_of(view: &FolderView) -> Option<(PathBuf, Shows)> {
    let layouts = [Layout::Icons, Layout::Details];
    let layout = layouts.into_iter().find(|it| word_of(*it) == view.layout)?;
    let by = By::ALL.into_iter().find(|by| word_by(*by) == view.sort)?;
    let sorting = Sorting {
        by,
        is_reversed: view.is_reversed,
    };
    Some((folder_of(&view.folder)?, Shows { layout, sorting }))
}

/// Who hears of what is kept whenever that is not the same any more.
type Tell = Box<dyn Fn(&Arc<Kept>) + Send + Sync>;

/// All that the windows and the thread that stores it have of it.
#[derive(Clone)]
pub struct Keeper(Arc<Shared>);

struct Shared {
    inside: Mutex<Inside>,
    /// Everything is stored.
    is_stored: Condvar,
    tell: Tell,
}

struct Inside {
    kept: Arc<Kept>,
    /// What was set and is not in the registry yet, in this order.
    unstored: Vec<Change>,
    /// Has the thread look at it.
    tx: Option<Sender<()>>,
}

impl Keeper {
    /// Nothing is stored before there is [`Self::follow`].
    pub fn new(tell: impl Fn(&Arc<Kept>) + Send + Sync + 'static) -> Self {
        Self(Arc::new(Shared {
            inside: Mutex::new(Inside {
                kept: Arc::default(),
                unstored: Vec::new(),
                tx: None,
            }),
            is_stored: Condvar::new(),
            tell: Box::new(tell),
        }))
    }

    fn inside(&self) -> MutexGuard<'_, Inside> {
        self.0.inside.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[must_use]
    pub fn kept(&self) -> Arc<Kept> {
        Arc::clone(&self.inside().kept)
    }

    /// The user has set this. All windows hear of it at once, and it is stored when that can be.
    pub fn change(&self, change: Change) {
        let mut inside = self.inside();
        let mut kept = Kept::clone(&inside.kept);
        kept.change(&change);
        if kept == *inside.kept {
            return;
        }
        // Without a registry it does not become ever more.
        inside
            .unstored
            .retain(|other| !is_undone_by(other, &change));
        inside.unstored.push(change);
        if inside.unstored.len() > MOST_UNSTORED {
            inside.unstored.remove(0);
        }
        if let Some(tx) = &inside.tx {
            let _ = tx.send(());
        }
        self.set(inside, kept);
    }

    fn set(&self, mut inside: MutexGuard<'_, Inside>, kept: Kept) {
        if *inside.kept == kept {
            return;
        }
        inside.kept = Arc::new(kept);
        // With the lock, so that the last one that is told is the last there was.
        (self.0.tell)(&inside.kept);
    }

    /// What the registry has, with what is not in there yet. True if there is something like that.
    fn read(&self, files: Files) -> bool {
        let inside = self.inside();
        let mut kept = Kept::of(files);
        kept.is_known = true;
        for change in &inside.unstored {
            kept.change(change);
        }
        let is_more = !inside.unstored.is_empty();
        self.set(inside, kept);
        is_more
    }

    /// Have the registry as it is set here, and what is set here as it is there.
    fn agree(&self, registry: &Registry) -> Result<(), RegistryError> {
        let before = Files::load(registry)?;
        if !self.read(before.clone()) {
            return Ok(());
        }
        let (kept, count) = {
            let inside = self.inside();
            (Arc::clone(&inside.kept), inside.unstored.clone())
        };
        kept.stored().save_changes(&before, registry)?;
        let mut inside = self.inside();
        // More may have been set meanwhile, and something may have been set again.
        inside.unstored.retain(|change| !count.contains(change));
        if inside.unstored.is_empty() {
            self.0.is_stored.notify_all();
        }
        Ok(())
    }

    /// Keep it in `registry` from now on. It says when what is there is known, of which the windows
    /// hear then, and is at its end if that is never.
    pub fn follow(&self, registry: Registry) -> Receiver<()> {
        let (tx, wanted) = channel();
        let (known, is_known) = channel();
        self.inside().tx = Some(tx.clone());
        let keeper = self.clone();
        let work = move || keeper.work(&registry, &tx, &wanted, &known);
        let thread = std::thread::Builder::new().name("files-kept".into());
        if let Err(err) = thread.spawn(work) {
            tracing::warn!(%err, "nothing that is set for the windows is kept");
            self.inside().tx = None;
        }
        is_known
    }

    fn work(
        &self,
        registry: &Registry,
        tx: &Sender<()>,
        wanted: &Receiver<()>,
        known: &Sender<()>,
    ) {
        let (mut wait, mut is_watched) = (RETRY.0, false);
        loop {
            // First, so that nothing is missed in between.
            let watched = match is_watched {
                true => Ok(()),
                false => {
                    let tx = tx.clone();
                    let root = icedtea_registry_schema::files::ROOT.to_owned();
                    registry.watch(root, move |_, _| {
                        let _ = tx.send(());
                    })
                }
            };
            is_watched = watched.is_ok();
            let done = watched.and_then(|()| self.agree(registry));
            if let Err(err) = &done
                && wait == RETRY.0
            {
                tracing::warn!(%err, "what is set for the windows cannot be read or stored yet");
            }
            let again = done.is_err() && wait < RETRY.1;
            if done.is_ok() {
                let _ = known.send(());
            }
            // After a while it is tried only when there is something new: a registry that is of an
            // older version stays so until the next login, and comes with a signal if it is late.
            if again {
                let _ = wanted.recv_timeout(wait);
                wait *= 2;
            } else if wanted.recv().is_ok() {
                wait = RETRY.0;
            } else {
                return;
            }
            // A few at once are one.
            while wanted.recv_timeout(Duration::from_millis(20)).is_ok() {}
        }
    }

    /// Wait until all is stored, before the program ends. False if that takes longer than `limit`.
    pub fn finish(&self, limit: Duration) -> bool {
        let end = Instant::now() + limit;
        let mut inside = self.inside();
        while inside.tx.is_some() && !inside.unstored.is_empty() {
            let Some(left) = end.checked_duration_since(Instant::now()) else {
                return false;
            };
            let waited = self.0.is_stored.wait_timeout(inside, left);
            inside = waited.unwrap_or_else(PoisonError::into_inner).0;
        }
        inside.unstored.is_empty()
    }
}

/// Whether nothing is left of `change` after `next`.
fn is_undone_by(change: &Change, next: &Change) -> bool {
    use Change::{AddPlace, Hidden, Panel, RemovePlace, Shows};
    match (change, next) {
        (AddPlace(one) | RemovePlace(one), AddPlace(other) | RemovePlace(other))
        | (Shows(one, _), Shows(other, _)) => one == other,
        (Hidden(_), Hidden(_)) | (Panel(_), Panel(_)) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt as _;
    use std::sync::atomic::{AtomicBool, Ordering};

    use icedtea_registry::Store;

    const LONG: Duration = Duration::from_secs(60);

    fn store() -> Arc<Mutex<Store>> {
        let store = Store::in_memory(icedtea_registry_schema::schema()).expect("a store");
        Arc::new(Mutex::new(store))
    }

    fn keeper() -> Keeper {
        Keeper::new(|_| {})
    }

    fn shows(layout: Layout, by: By) -> Shows {
        let sorting = Sorting::by(by);
        Shows { layout, sorting }
    }

    /// What one sets is there the next time, whatever the folder is called.
    // Mutation checks: store only the one that was set last; leave out a name that is no text.
    #[test]
    fn what_was_set_is_there_again() {
        let (store, one) = (store(), keeper());
        assert!(
            one.follow(Registry::direct(store.clone()))
                .recv_timeout(LONG)
                .is_ok()
        );
        let odd = PathBuf::from(std::ffi::OsStr::from_bytes(b"/a b%20/\xff\n\"#?"));
        let reversed = Shows {
            layout: Layout::Details,
            sorting: Sorting {
                by: By::Size,
                is_reversed: false,
            },
        };
        for change in [
            Change::AddPlace(odd.clone()),
            Change::AddPlace("/b".into()),
            Change::AddPlace("/c".into()),
            Change::RemovePlace("/b".into()),
            Change::Hidden(true),
            Change::Panel(false),
            Change::Shows(odd.clone(), reversed),
            Change::Shows("/b".into(), shows(Layout::Icons, By::Changed)),
        ] {
            one.change(change);
        }
        assert!(one.finish(LONG));
        let other = keeper();
        assert!(
            other
                .follow(Registry::direct(store))
                .recv_timeout(LONG)
                .is_ok()
        );
        assert_eq!(other.kept(), one.kept());
        let kept = other.kept();
        assert_eq!(kept.places, [odd.clone(), "/c".into()]);
        assert!(kept.has_hidden && !kept.has_panel && kept.is_known);
        assert_eq!(kept.shows(&odd), reversed);
    }

    /// What was set before the registry could be had is not lost, and neither is what was in there.
    // Mutation checks: take what is there instead; store over it what there is without it; give up
    // after the first time.
    #[test]
    fn a_registry_that_comes_late_gets_what_was_set() {
        let (store, before) = (store(), keeper());
        assert!(
            before
                .follow(Registry::direct(store.clone()))
                .recv_timeout(LONG)
                .is_ok()
        );
        before.change(Change::AddPlace("/before".into()));
        before.change(Change::Panel(false));
        assert!(before.finish(LONG));

        let fails = Arc::new(AtomicBool::new(true));
        let is_gone = Arc::clone(&fails);
        let registry =
            Registry::direct_failing(store.clone(), move |_, _| is_gone.load(Ordering::Relaxed));
        let keeper = keeper();
        let known = keeper.follow(registry);
        assert!(known.recv_timeout(Duration::from_millis(50)).is_err());
        keeper.change(Change::AddPlace("/after".into()));
        keeper.change(Change::Hidden(true));
        assert!(!keeper.finish(Duration::from_millis(50)));
        assert_eq!(keeper.kept().places, [Path::new("/after")]);
        fails.store(false, Ordering::Relaxed);
        assert!(keeper.finish(LONG));
        let kept = keeper.kept();
        assert_eq!(kept.places, [Path::new("/before"), Path::new("/after")]);
        assert!(kept.has_hidden && !kept.has_panel);
        let stored = Files::load(&Registry::direct(store)).expect("read");
        assert_eq!(stored.places, ["file:///before", "file:///after"]);
    }

    /// What is set while something else is being stored is stored too.
    // Mutation check: take all for stored after that.
    #[test]
    fn what_is_set_meanwhile_is_not_lost() {
        let (store, keeper) = (store(), keeper());
        let (meanwhile, is_first) = (keeper.clone(), AtomicBool::new(true));
        let registry = Registry::direct_failing(store.clone(), move |call, _| {
            if !call.starts_with("get") && is_first.swap(false, Ordering::Relaxed) {
                meanwhile.change(Change::Hidden(true));
            }
            false
        });
        let known = keeper.follow(registry);
        assert!(known.recv_timeout(LONG).is_ok());
        keeper.change(Change::AddPlace("/a".into()));
        assert!(keeper.finish(LONG));
        let stored = Files::load(&Registry::direct(store)).expect("read");
        assert_eq!((stored.places.len(), stored.show_hidden), (1, true));
    }

    /// A folder is as the nearest one above it that was set.
    // Mutation checks: take the first one; take the top one; go by the text of the path.
    #[test]
    fn a_folder_is_shown_as_the_one_above_it() {
        let mut kept = Kept::default();
        let (top, near) = (
            shows(Layout::Details, By::Size),
            shows(Layout::Icons, By::Type),
        );
        kept.change(&Change::Shows("/a".into(), top));
        kept.change(&Change::Shows("/a/b".into(), near));
        let of = |path: &str| kept.shows(Path::new(path));
        assert_eq!((of("/a"), of("/a/c/d")), (top, top));
        assert_eq!((of("/a/b"), of("/a/b/c")), (near, near));
        assert_eq!((of("/"), of("/a2")), (Shows::default(), Shows::default()));
    }

    /// There is an end to it, and what was set last stays.
    // Mutation checks: let the newest go; count one that is set again twice.
    #[test]
    fn there_is_an_end_to_what_is_kept() {
        let mut kept = Kept::default();
        let set = shows(Layout::Details, By::Name);
        let path = |at: usize| PathBuf::from(format!("/a/{at}"));
        kept.change(&Change::Shows(path(0), shows(Layout::Icons, By::Size)));
        kept.change(&Change::Shows(path(0), set));
        assert_eq!(kept.shows(&path(0)), set, "what was set last counts");
        for at in 0..MOST_FOLDERS {
            kept.change(&Change::Shows(path(at), set));
        }
        kept.change(&Change::Shows(path(0), set));
        kept.change(&Change::Shows("/b".into(), set));
        assert_eq!(kept.folders.len(), MOST_FOLDERS);
        let has = |kept: &Kept, path: &Path| kept.folders.iter().any(|(of, _)| of == path);
        assert!(has(&kept, &path(0)) && !has(&kept, &path(1)) && has(&kept, &path(2)));
        for at in 0..2 * MOST_PLACES {
            kept.change(&Change::AddPlace(path(at)));
            kept.change(&Change::AddPlace(path(at)));
        }
        assert_eq!(kept.places.len(), MOST_PLACES);
        assert_eq!(kept.places.last(), Some(&path(MOST_PLACES - 1)));
        let long = PathBuf::from(format!("/{}", "a".repeat(LONGEST)));
        kept.change(&Change::Shows(long.clone(), set));
        assert!(!has(&kept, &long));
    }

    /// What does not belong there, as another program may have left it, is left out.
    // Mutation check: take an address for a path.
    #[test]
    fn nonsense_in_the_registry_is_left_out() {
        let view = |folder: &str, layout: &str, sort: &str| FolderView {
            folder: folder.to_owned(),
            layout: layout.to_owned(),
            sort: sort.to_owned(),
            is_reversed: true,
        };
        let places = [
            "file:///a",
            "",
            "a",
            "smb://b/c",
            "file:///a",
            "file:///%00",
        ];
        let kept = Kept::of(Files {
            places: places.map(str::to_owned).to_vec(),
            folders: vec![
                view("smb://b", "icons", "name"),
                view("file:///a", "icons", "colour"),
                view("file:///a", "tree", "name"),
                view("file:///b", "details", "name"),
            ],
            ..Files::default()
        });
        assert_eq!(kept.places, [Path::new("/a")]);
        assert_eq!(kept.folders.len(), 1);
    }

    /// However long they are, the registry takes them, and the oldest make room.
    // Mutation checks: count the folders alone; count the places alone; let the newest go.
    #[test]
    fn long_ones_can_be_stored_too() {
        let (store, keeper) = (store(), keeper());
        let known = keeper.follow(Registry::direct(store.clone()));
        assert!(known.recv_timeout(LONG).is_ok());
        // Each sign is three in an address.
        let path = |at: usize| PathBuf::from(format!("/{at}/{}", " ".repeat(LONGEST / 3 - 20)));
        for at in 0..MOST_PLACES {
            keeper.change(Change::AddPlace(path(at)));
            let set = shows(Layout::Details, By::Name);
            keeper.change(Change::Shows(path(at), set));
        }
        assert!(keeper.finish(LONG));
        let stored = Kept::of(Files::load(&Registry::direct(store)).expect("read"));
        let kept = keeper.kept();
        assert_eq!(
            (&stored.places, &stored.folders),
            (&kept.places, &kept.folders)
        );
        assert!((20..MOST_PLACES).contains(&kept.places.len()));
        assert!((20..MOST_PLACES).contains(&kept.folders.len()));
        assert_eq!(kept.places[0], path(0));
        let last = kept.folders.last().expect("some");
        assert_eq!(last.0, path(MOST_PLACES - 1));
    }

    /// All windows hear of a change once, whoever made it, and of nothing that is none.
    // Mutation checks: tell only once it is stored; tell of each change.
    #[test]
    fn windows_hear_of_what_has_changed() {
        let (tx, told) = channel();
        let keeper = Keeper::new(move |kept| tx.send(kept.has_hidden).expect("heard"));
        keeper.change(Change::Hidden(true));
        keeper.change(Change::Hidden(true));
        keeper.change(Change::RemovePlace("/a".into()));
        keeper.change(Change::Hidden(false));
        assert_eq!(told.try_iter().collect::<Vec<_>>(), [true, false]);
        assert_eq!(keeper.inside().unstored, [Change::Hidden(false)]);
    }
}
