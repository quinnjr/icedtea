//! What the Start menu keeps in the registry. The menus read and change it in memory. One thread
//! reads and writes the registry for the life of the shell, so that no menu waits for one that
//! hangs, and what one menu has changed is there in the next.

use std::cell::OnceCell;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use icedtea_registry::{Registry, RegistryError, bus};
use icedtea_registry_schema::{Behavior, LauncherConfig, ROOT};
use icedtea_ui::view::InboxSender;

use crate::launcher_view::{LauncherMsg, persist_launcher_config};

/// What the menu reads.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Loaded {
    pub launcher: LauncherConfig,
    /// The terminal that apps open in, if that can be read.
    pub terminal: Option<String>,
    pub saving: Saving,
}

/// What became of the changes that the menus made.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Saving {
    /// They are stored, or about to be.
    #[default]
    Works,
    /// Some could not be stored yet.
    Fails,
    /// The registry took one for wrong, for this reason, and it is dropped.
    Refused(String),
}

impl Saving {
    /// What the menu says of it.
    #[must_use]
    pub fn text(&self) -> Option<String> {
        match self {
            Self::Works => None,
            Self::Fails => Some("Your changes to the menu are not saved yet".to_string()),
            Self::Refused(why) => Some(format!("A change to the menu cannot be saved: {why}")),
        }
    }
}

#[derive(Default)]
struct State {
    /// What the registry has, once that is known.
    stored: Option<LauncherConfig>,
    /// What there is to be: that, and what the menus have changed since. Before it is known,
    /// what they did without it.
    wanted: LauncherConfig,
    terminal: Option<String>,
    saving: Saving,
    /// It is to be read: at first, and whenever it was changed.
    is_old: bool,
    /// The menu that was opened last.
    menu: Option<InboxSender<LauncherMsg>>,
    /// How often the apps may have become others: see [`MenuStore::look_again`].
    looks: u64,
}

impl State {
    fn loaded(&self) -> Loaded {
        Loaded {
            launcher: self.wanted.clone(),
            terminal: self.terminal.clone(),
            saving: self.saving.clone(),
        }
    }

    /// What there is to be, but for what is stored already.
    fn is_unsaved(&self) -> bool {
        self.stored.as_ref().unwrap_or(&LauncherConfig::default()) != &self.wanted
    }

    /// Whether the menu that is open was told.
    fn tell_menu(&self, news: LauncherMsg) -> bool {
        let menu = self.menu.as_ref();
        menu.is_some_and(|menu| menu.send(news).is_ok())
    }

    /// A refusal that no menu was told of yet comes before all else.
    fn set_saving(&mut self, saving: Saving) {
        let refused = |saving: &Saving| matches!(saving, Saving::Refused(_));
        if self.saving != saving && (refused(&saving) || !refused(&self.saving)) {
            self.saving = saving;
            if self.tell_menu(LauncherMsg::Saving(self.saving.clone())) {
                self.refusal_is_told();
            }
        }
    }

    /// Once is enough: there is nothing left of it.
    fn refusal_is_told(&mut self) {
        if matches!(self.saving, Saving::Refused(_)) {
            self.saving = Saving::Works;
        }
    }
}

/// The way to what the menus have in common. See the module's own doc.
#[derive(Clone, Default)]
pub struct MenuStore(Arc<(Mutex<State>, Condvar)>);

impl MenuStore {
    /// `connect` opens the registry, which is read at once. `bar` is given the pins of the bar
    /// whenever they are others than before, whether or not they can be saved, and whenever it is
    /// to look again which apps these are.
    pub fn new(
        connect: impl Fn() -> Result<Registry, RegistryError> + Send + 'static,
        bar: impl Fn(&[String]) + Send + 'static,
    ) -> MenuStore {
        let store = MenuStore::default();
        store.state().is_old = true;
        let (served, told) = (store.clone(), store.clone());
        let thread = |name: &str| std::thread::Builder::new().name(name.into());
        let spawned = thread("launcher-store").spawn(move || served.serve(connect));
        if let Err(err) = spawned {
            tracing::error!(%err, "the menu has no pins, and saves none");
        }
        // Not by the one that serves, which the registry may hold up.
        if let Err(err) = thread("launcher-bar").spawn(move || told.tell(bar)) {
            tracing::error!(%err, "the bar has new pins only after the next login");
        }
        store
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn has_changed(&self) {
        self.0.1.notify_all();
    }

    /// What there is, if that is known by now. If not, `menu` hears of it once it is, as
    /// [`LauncherMsg::ConfigCame`]. It also hears whether what it changes can be saved.
    pub fn load(&self, menu: InboxSender<LauncherMsg>) -> Option<Loaded> {
        let mut state = self.state();
        state.menu = Some(menu);
        if state.stored.is_none() {
            if state.saving != Saving::Works {
                state.tell_menu(LauncherMsg::Saving(state.saving.clone()));
            }
            return None;
        }
        let loaded = state.loaded();
        state.refusal_is_told();
        Some(loaded)
    }

    /// Have what `now` has that `before` had not, for the next menu and in the registry.
    pub fn save(&self, before: &LauncherConfig, now: &LauncherConfig) {
        self.state().wanted.take_changes(before, now);
        self.has_changed();
    }

    /// Add what a menu has that never had what is stored.
    pub fn join(&self, early: &LauncherConfig) {
        self.state().wanted.join(early);
        self.has_changed();
    }

    /// Have the bar look its pins up again: a menu reads the apps that there are as it opens, and
    /// some may be installed or gone by the time it closes.
    pub fn look_again(&self) {
        self.state().looks += 1;
        self.has_changed();
    }

    /// Keep `bar` up to date, for ever. Whatever it does, no menu waits for it.
    fn tell(&self, bar: impl Fn(&[String])) {
        let mut told = None;
        let mut state = self.state();
        loop {
            let now = (state.wanted.taskbar_pinned.clone(), state.looks);
            // Not before it is known what is stored: these replace what the bar has.
            if state.stored.is_none() || told.as_ref() == Some(&now) {
                let woken = self.0.1.wait(state);
                state = woken.unwrap_or_else(PoisonError::into_inner);
                continue;
            }
            drop(state);
            bar(&now.0);
            told = Some(now);
            state = self.state();
        }
    }

    /// Keep what is known and what is stored the same, for ever.
    fn serve(&self, connect: impl Fn() -> Result<Registry, RegistryError>) {
        let open = || {
            let (registry, store) = (connect()?, self.clone());
            registry.watch(ROOT.to_string(), move |_, _| {
                store.state().is_old = true;
                store.has_changed();
            })?;
            Ok::<_, RegistryError>(registry)
        };
        let opened = OnceCell::new();
        let mut failures = 0;
        loop {
            let mut state = self.state();
            // However that has come about: a change may have been undone.
            if !state.is_unsaved() {
                state.set_saving(Saving::Works);
            }
            while !state.is_old && !state.is_unsaved() {
                let woken = self.0.1.wait(state);
                state = woken.unwrap_or_else(PoisonError::into_inner);
            }
            drop(state);
            let work = || {
                if opened.get().is_none() {
                    let _ = opened.set(open()?);
                }
                opened.get().map_or(Ok(()), |registry| {
                    self.read(registry).and_then(|()| self.write(registry))
                })
            };
            let Err(err) = work() else {
                failures = 0;
                continue;
            };
            if failures == 0 {
                tracing::warn!(%err, "the registry does not work for the menu; trying again");
            }
            let mut state = self.state();
            if state.is_unsaved() {
                state.set_saving(Saving::Fails);
            }
            // The next change is another reason to try.
            let _ = self.0.1.wait_timeout(state, again(failures));
            failures += 1;
        }
    }

    fn read(&self, registry: &Registry) -> Result<(), RegistryError> {
        if !std::mem::take(&mut self.state().is_old) {
            return Ok(());
        }
        let read = LauncherConfig::load(registry);
        let terminal = Behavior::load(registry)
            .inspect_err(|err| tracing::warn!(%err, "the terminal setting is unreadable"));
        let mut state = self.state();
        let stored = read.inspect_err(|_| state.is_old = true)?;
        if let Ok(behavior) = terminal {
            state.terminal = Some(behavior.terminal);
        }
        let before = state.stored.replace(stored.clone());
        self.has_changed();
        let ours = std::mem::replace(&mut state.wanted, stored);
        if let Some(before) = before {
            state.wanted.take_changes(&before, &ours);
            if state.wanted != ours {
                let news = Arc::new((ours, state.wanted.clone()));
                state.tell_menu(LauncherMsg::StoreChanged(news));
            }
            return Ok(());
        }
        state.wanted.join(&ours);
        state.tell_menu(LauncherMsg::ConfigCame(Arc::new(state.loaded())));
        Ok(())
    }

    /// Write each part that has changed. One that the registry would refuse each time, or of
    /// which it keeps what is damaged, is as it is stored from then on, and the menu that is
    /// open and the bar hear what that is.
    fn write(&self, registry: &Registry) -> Result<(), RegistryError> {
        for take in LauncherConfig::PARTS {
            let state = self.state();
            let Some(mut stored) = state.stored.clone() else {
                return Ok(());
            };
            let wanted = state.wanted.clone();
            drop(state);
            let mut next = stored.clone();
            take(&mut next, &wanted);
            if next == stored {
                continue;
            }
            let why = match persist_launcher_config(registry, &stored, &next) {
                Ok(damaged) if damaged.is_empty() => {
                    self.state().stored = Some(next);
                    continue;
                }
                Ok(damaged) => {
                    // The rest of the part is stored.
                    take(&mut stored, &LauncherConfig::load(registry)?);
                    format!("{} is damaged", damaged.join(", "))
                }
                Err(err) if err.is_passing() => return Err(err),
                Err(err) => err.to_string(),
            };
            tracing::error!(%why, "a change to the menu is dropped");
            let mut state = self.state();
            state.stored = Some(stored.clone());
            state.set_saving(Saving::Refused(why));
            // Unless it was changed again.
            let mut same = state.wanted.clone();
            take(&mut same, &wanted);
            if same == state.wanted {
                take(&mut state.wanted, &stored);
                let mut now = wanted.clone();
                take(&mut now, &stored);
                self.has_changed();
                state.tell_menu(LauncherMsg::StoreChanged(Arc::new((wanted, now))));
            }
        }
        Ok(())
    }
}

/// How long to wait after so many failures before the next try.
fn again(failures: u32) -> Duration {
    bus::backoff(failures) / if cfg!(test) { 50 } else { 1 }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::sync::{Mutex, mpsc};
    use std::time::Instant;

    use icedtea_registry::Store;
    use icedtea_ui::view::Inbox;

    use super::*;

    const ANSWERS: u8 = 0;
    /// As a daemon that is stopped, until it goes on.
    const HANGS: u8 = 1;
    /// As one that is being started again.
    const FAILS: u8 = 2;

    /// A registry with one pin, and what the daemon does.
    fn fake() -> (Registry, Arc<AtomicU8>) {
        let store = Store::in_memory(icedtea_registry_schema::schema()).expect("a store");
        let store = Arc::new(Mutex::new(store));
        config(&["stored"])
            .save(&Registry::direct(Arc::clone(&store)))
            .expect("save");
        let state = Arc::new(AtomicU8::new(ANSWERS));
        let is = Arc::clone(&state);
        let registry = Registry::direct_failing(store, move |_, _| {
            while is.load(Ordering::SeqCst) == HANGS {
                std::thread::sleep(Duration::from_millis(5));
            }
            is.load(Ordering::SeqCst) == FAILS
        });
        (registry, state)
    }

    fn config(pinned: &[&str]) -> LauncherConfig {
        LauncherConfig {
            pinned: pinned.iter().map(ToString::to_string).collect(),
            ..LauncherConfig::default()
        }
    }

    fn store(registry: &Registry) -> MenuStore {
        let registry = registry.clone();
        MenuStore::new(move || Ok(registry.clone()), |_| {})
    }

    const LONG: Duration = Duration::from_secs(20);

    /// Wait for what `get` returns.
    fn wait_for<T>(what: &str, mut get: impl FnMut() -> Option<T>) -> T {
        let start = Instant::now();
        loop {
            if let Some(got) = get() {
                return got;
            }
            assert!(start.elapsed() < LONG, "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The menu that opens once the pins are there, and its messages.
    fn open(store: &MenuStore) -> (LauncherConfig, Inbox<LauncherMsg>) {
        let (inbox, tx) = Inbox::new().expect("an inbox");
        let loaded = wait_for("no pins", || store.load(tx.clone()));
        while inbox.try_recv().is_some() {}
        (loaded.launcher, inbox)
    }

    fn news(inbox: &Inbox<LauncherMsg>) -> Saving {
        wait_for("nobody is told", || match inbox.try_recv() {
            Some(LauncherMsg::Saving(saving)) => Some(saving),
            _ => None,
        })
    }

    /// Slow, silent for a while, or being started again: the menu opens, and has it later.
    // Mutation check: wait for it; drop what comes late; give up when a read fails.
    #[test]
    fn a_menu_that_opens_before_its_pins_are_there_has_them_when_they_come() {
        for trouble in [HANGS, FAILS] {
            let (registry, state) = fake();
            state.store(trouble, Ordering::SeqCst);
            let (inbox, tx) = Inbox::new().expect("an inbox");
            let start = Instant::now();
            let loaded = store(&registry).load(tx);
            assert_eq!(loaded, None);
            assert!(start.elapsed() < Duration::from_secs(5), "it waited");
            assert!(inbox.try_recv().is_none());
            state.store(ANSWERS, Ordering::SeqCst);
            let late = wait_for("it never came", || match inbox.try_recv() {
                Some(LauncherMsg::ConfigCame(loaded)) => Some(loaded),
                _ => None,
            });
            assert_eq!(late.launcher.pinned, ["stored"]);
        }
    }

    /// Whatever the registry does, a menu opens at once with what the ones before it have
    /// changed, and that is stored once it can be, with what was changed elsewhere meanwhile.
    /// The menu that is open hears that it is not, and that it is.
    // Mutation checks: write before answering; give the next menu only what is stored; write all
    // of it; do not try again by itself; tell nobody, or not that it is over; count only a
    // failure to write.
    #[test]
    fn no_menu_waits_for_what_is_not_saved_yet() {
        for trouble in [ANSWERS, HANGS, FAILS] {
            let (registry, state) = fake();
            let store = store(&registry);
            let (opened, inbox) = open(&store);
            state.store(trouble, Ordering::SeqCst);
            store.save(&opened, &config(&["stored", "first"]));
            if trouble == FAILS {
                assert_eq!(news(&inbox), Saving::Fails);
            }
            for (pins, more) in [
                (&["stored", "first"][..], &["stored", "first", "second"][..]),
                (&["stored", "first", "second"], &["second"]),
            ] {
                let start = Instant::now();
                let (inbox, tx) = Inbox::new().expect("an inbox");
                let next = store.load(tx).expect("it is known");
                assert!(start.elapsed() < Duration::from_secs(1), "it waited");
                assert_eq!(next.launcher.pinned, pins, "{trouble}");
                if trouble == FAILS {
                    assert_eq!(next.saving, Saving::Fails);
                }
                store.save(&next.launcher, &config(more));
                drop(inbox);
            }
            let (_, last) = open(&store);
            state.store(ANSWERS, Ordering::SeqCst);
            wait_for("it is never stored", || {
                let stored = LauncherConfig::load(&registry).expect("load");
                (stored.pinned == ["second"]).then_some(())
            });
            if trouble == FAILS {
                assert_eq!(news(&last), Saving::Works);
            }
        }
    }

    /// A pin that could not be saved is taken away again: there is nothing left to save.
    // Mutation check: say so only after a write.
    #[test]
    fn a_change_that_is_undone_needs_no_saving() {
        let (registry, state) = fake();
        let store = store(&registry);
        let (opened, inbox) = open(&store);
        state.store(FAILS, Ordering::SeqCst);
        let pinned = config(&["stored", "pin"]);
        store.save(&opened, &pinned);
        assert_eq!(news(&inbox), Saving::Fails);
        store.save(&pinned, &opened);
        assert_eq!(news(&inbox), Saving::Works);
        assert_eq!(open(&store).0, opened);
    }

    /// The disk is full, and what is read again meanwhile, as others have changed it, has none of
    /// what a menu has pinned.
    // Mutation check: go by what was read.
    #[test]
    fn what_is_not_saved_yet_outlasts_the_changes_of_others() {
        let memory = Store::in_memory(icedtea_registry_schema::schema()).expect("a store");
        let memory = Arc::new(Mutex::new(memory));
        let direct = Registry::direct(Arc::clone(&memory));
        let is_full = Arc::new(AtomicU8::new(1));
        let full = Arc::clone(&is_full);
        let registry = Registry::direct_failing(memory, move |what, _| {
            ["set", "set_many", "commit"].contains(&what) && full.load(Ordering::SeqCst) == 1
        });
        let store = store(&registry);
        let (opened, inbox) = open(&store);
        store.save(&opened, &config(&["pin"]));
        assert_eq!(news(&inbox), Saving::Fails);
        let theirs = LauncherConfig {
            taskbar_pinned: vec!["theirs".to_string()],
            ..LauncherConfig::default()
        };
        theirs.save(&direct).expect("save");
        store.state().is_old = true;
        store.has_changed();
        let both = LauncherConfig {
            pinned: vec!["pin".to_string()],
            ..theirs
        };
        wait_for("the next menu lacks some", || {
            (open(&store).0 == both).then_some(())
        });
        is_full.store(0, Ordering::SeqCst);
        wait_for("it is never stored", || {
            let stored = LauncherConfig::load(&direct).expect("load");
            (stored == both).then_some(())
        });
    }

    /// Something else changes the pins while a menu is open. The menu hears what there was and
    /// what there is, with what is not saved yet still in it, and nothing of its own changes.
    // Mutation checks: tell nobody; tell it of each read; say what is stored.
    #[test]
    fn the_open_menu_hears_what_others_change() {
        let (registry, state) = fake();
        let store = store(&registry);
        let (opened, inbox) = open(&store);
        let is_stored = |what: &LauncherConfig| {
            wait_for("it is never stored", || {
                let stored = LauncherConfig::load(&registry).expect("load");
                (stored == *what).then_some(())
            });
            wait_for("it is not known", || {
                (!store.state().is_unsaved()).then_some(())
            });
        };
        let ours = config(&["stored", "ours"]);
        store.save(&opened, &ours);
        is_stored(&ours);
        let read_again = || {
            let mut state = store.state();
            (state.is_old, state.terminal) = (true, None);
            store.has_changed();
            drop(state);
            wait_for("it is never read", || store.state().terminal.clone())
        };
        read_again();
        assert!(inbox.try_recv().is_none(), "it knows");

        state.store(FAILS, Ordering::SeqCst);
        let both = |pinned: &[&str]| LauncherConfig {
            taskbar_pinned: vec!["unsaved".to_string()],
            ..config(pinned)
        };
        store.save(&ours, &both(&["stored", "ours"]));
        assert_eq!(news(&inbox), Saving::Fails);
        state.store(ANSWERS, Ordering::SeqCst);
        config(&["theirs"])
            .save_changes(&ours, &registry)
            .expect("save");
        read_again();
        let heard = wait_for("nobody is told", || match inbox.try_recv() {
            Some(LauncherMsg::StoreChanged(heard)) => Some(heard),
            _ => None,
        });
        assert_eq!(*heard, (both(&["stored", "ours"]), both(&["theirs"])));
        is_stored(&both(&["theirs"]));
    }

    /// Nobody was there to hear that a change is refused, and then the registry is away. It is
    /// said in the next menu all the same.
    // Mutation check: put what happens next in its place.
    #[test]
    fn a_refusal_is_said_even_if_nothing_can_be_saved_after_it() {
        let memory = Store::in_memory(icedtea_registry_schema::schema()).expect("a store");
        let memory = Arc::new(Mutex::new(memory));
        let direct = Registry::direct(Arc::clone(&memory));
        // How many more writes fail.
        let fails = Arc::new(AtomicU8::new(0));
        let left = Arc::clone(&fails);
        let registry = Registry::direct_failing(memory, move |what, _| {
            let is_write = ["set", "set_many", "commit"].contains(&what);
            let fewer = |left: u8| left.checked_sub(1);
            is_write
                && left
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, fewer)
                    .is_ok()
        });
        let store = store(&registry);
        let (opened, inbox) = open(&store);
        drop(inbox);
        let mut now = opened.clone();
        now.pinned = vec![String::new(); icedtea_registry::limits::MAX_LIST_LEN + 1];
        store.save(&opened, &now);
        wait_for("it is not refused", || {
            matches!(store.state().saving, Saving::Refused(_)).then_some(())
        });
        fails.store(4, Ordering::SeqCst);
        let mut then = opened.clone();
        then.taskbar_pinned = vec!["bar".to_string()];
        store.save(&opened, &then);
        wait_for("it is never stored", || {
            let stored = LauncherConfig::load(&direct).expect("load");
            (stored.taskbar_pinned == then.taskbar_pinned).then_some(())
        });
        assert_eq!(fails.load(Ordering::SeqCst), 0, "it was away");
        let (inbox, tx) = Inbox::new().expect("an inbox");
        let next = store.load(tx).expect("it is known");
        assert!(matches!(next.saving, Saving::Refused(_)), "{next:?}");
        drop(inbox);
    }

    /// Two menus that closed while the registry hung: nothing they did is lost, nor what is
    /// stored.
    // Mutation checks: save without what is stored; drop it; tell the bar only the early pins.
    #[test]
    fn what_menus_did_without_the_stored_settings_is_added_to_them() {
        let (registry, state) = fake();
        state.store(HANGS, Ordering::SeqCst);
        let (told, bar) = mpsc::channel();
        let direct = registry.clone();
        let store = MenuStore::new(
            move || Ok(direct.clone()),
            move |pins| drop(told.send(pins.to_vec())),
        );
        for id in ["one", "two"] {
            let early = LauncherConfig {
                taskbar_pinned: vec![id.to_string()],
                recency: [("app".to_string(), (1, 1))].into(),
                ..config(&[id])
            };
            store.join(&early);
        }
        std::thread::sleep(Duration::from_millis(100));
        assert!(bar.try_recv().is_err(), "this would replace its pins");
        state.store(ANSWERS, Ordering::SeqCst);
        let (next, _) = open(&store);
        assert_eq!(next.pinned, ["stored", "one", "two"]);
        assert_eq!(next.recency["app"], (2, 2));
        assert_eq!(bar.recv_timeout(LONG).expect("told"), ["one", "two"]);
        store.join(&config(&["three"]));
        wait_for("it is never stored", || {
            let stored = LauncherConfig::load(&registry).expect("load");
            (stored.pinned == ["stored", "one", "two", "three"]).then_some(stored)
        });
    }

    /// The pins are the same, but the app of one is gone, or there again.
    // Mutation checks: tell the bar only of other pins; tell it for ever.
    #[test]
    fn the_bar_looks_its_pins_up_again_when_the_apps_may_be_others() {
        let (registry, _) = fake();
        let (told, bar) = mpsc::channel();
        let store = MenuStore::new(
            move || Ok(registry.clone()),
            move |pins| drop(told.send(pins.to_vec())),
        );
        assert_eq!(bar.recv_timeout(LONG).expect("told"), [""; 0]);
        for _ in 0..2 {
            store.look_again();
            assert_eq!(bar.recv_timeout(LONG).expect("told again"), [""; 0]);
        }
        let more = bar.recv_timeout(Duration::from_millis(300));
        assert!(more.is_err(), "{more:?}");
    }

    /// The bar takes its time, as with a home directory that hangs, and the registry refuses a
    /// pin meanwhile. No menu waits for the bar, and what it has in the end is what there is.
    // Mutation checks: tell it with the state held; tell it from the menu as well.
    #[test]
    fn a_slow_bar_holds_up_no_menu_and_has_what_there_is_in_the_end() {
        let (registry, _) = fake();
        let (told, bar) = mpsc::channel();
        let (go_on, goes_on) = mpsc::channel::<()>();
        let direct = registry.clone();
        let store = MenuStore::new(
            move || Ok(direct.clone()),
            move |pins| {
                let _ = told.send(pins.to_vec());
                let _ = goes_on.recv();
            },
        );
        assert_eq!(bar.recv_timeout(LONG).expect("told"), [""; 0]);
        let start = Instant::now();
        let (opened, inbox) = open(&store);
        let with = |pins: Vec<String>| LauncherConfig {
            taskbar_pinned: pins,
            ..opened.clone()
        };
        let one = with(vec!["one".to_string()]);
        store.save(&opened, &one);
        // Or both are refused as one change.
        wait_for("it is never stored", || {
            let stored = LauncherConfig::load(&registry).expect("load");
            (stored == one).then_some(())
        });
        let many = icedtea_registry::limits::MAX_LIST_LEN + 1;
        store.save(&one, &with(vec!["app".to_string(); many]));
        while !matches!(news(&inbox), Saving::Refused(_)) {}
        assert_eq!(open(&store).0.taskbar_pinned.len(), 1);
        assert!(start.elapsed() < Duration::from_secs(5), "it waited");
        drop(go_on);
        assert_eq!(bar.recv_timeout(LONG).expect("told"), ["one"]);
        let more = bar.recv_timeout(Duration::from_millis(300));
        assert!(more.is_err(), "{more:?}");
    }
}
