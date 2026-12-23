//! What the Start menu keeps in the registry, read and written by one thread for the life of
//! the shell. The menu never waits for a registry that hangs, and what one menu has written is
//! there when the next one reads.

use std::sync::{Arc, mpsc};
use std::time::Duration;

use icedtea_registry::{Registry, RegistryError};
use icedtea_registry_schema::loading::until_it_works;
use icedtea_registry_schema::{Behavior, LauncherConfig};
use icedtea_ui::view::InboxSender;

use crate::launcher_view::{LauncherMsg, persist_launcher_config};

/// What the menu reads.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Loaded {
    pub launcher: LauncherConfig,
    /// The terminal that apps open in, if that can be read.
    pub terminal: Option<String>,
}

type Told = Box<dyn FnOnce(&[String]) + Send>;

enum Request {
    Load(mpsc::Sender<Loaded>),
    /// What there was when the menu was opened, and what there is now.
    Save(Box<(LauncherConfig, LauncherConfig)>),
    /// What was pinned and launched in a menu that closed before it had what is stored, and
    /// who takes the pins of the bar then.
    Join(Box<LauncherConfig>, Told),
}

/// The way to that thread. See the module's own doc.
#[derive(Clone)]
pub struct MenuStore(mpsc::Sender<Request>);

/// How often a write-back is tried while the registry can be read. As long as it cannot, there
/// is nothing to be had for the next menu either.
const SAVE_TRIES: u32 = 5;
const SAVE_AGAIN: Duration = Duration::from_millis(if cfg!(test) { 10 } else { 200 });

impl MenuStore {
    /// `connect` opens the registry, when it is first needed.
    pub fn new(
        connect: impl Fn() -> Result<Registry, RegistryError> + Send + 'static,
    ) -> MenuStore {
        let (requests, asked) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("launcher-store".into())
            .spawn(move || serve(&asked, connect));
        if let Err(err) = spawned {
            tracing::error!(%err, "the menu has no pins, and saves none");
        }
        MenuStore(requests)
    }

    /// What there is, if it comes within `limit`. If not, it goes to `late` when it does, as
    /// [`LauncherMsg::ConfigCame`].
    pub fn load(&self, limit: Duration, late: InboxSender<LauncherMsg>) -> Option<Loaded> {
        let (reply, answer) = mpsc::channel();
        let _ = self.0.send(Request::Load(reply));
        if let Ok(loaded) = answer.recv_timeout(limit) {
            return Some(loaded);
        }
        let forward = move || {
            if let Ok(loaded) = answer.recv() {
                let _ = late.send(LauncherMsg::ConfigCame(Arc::new(loaded)));
            }
        };
        let thread = std::thread::Builder::new().name("launcher-late".into());
        if let Err(err) = thread.spawn(forward) {
            tracing::error!(%err, "this menu has no pins");
        }
        None
    }

    /// Write what `now` has that `opened` had not.
    pub fn save(&self, opened: LauncherConfig, now: LauncherConfig) {
        let _ = self.0.send(Request::Save(Box::new((opened, now))));
    }

    /// Add what a menu has that never had what is stored, and give `told` the pins of the bar
    /// that there are then.
    pub fn join(&self, early: LauncherConfig, told: impl FnOnce(&[String]) + Send + 'static) {
        if early == LauncherConfig::default() {
            return;
        }
        let _ = self.0.send(Request::Join(Box::new(early), Box::new(told)));
    }
}

fn serve(asked: &mpsc::Receiver<Request>, connect: impl Fn() -> Result<Registry, RegistryError>) {
    let mut opened = None;
    while let Ok(request) = asked.recv() {
        let registry = opened.get_or_insert_with(|| until_it_works(&connect));
        match request {
            Request::Load(reply) => {
                let launcher = until_it_works(|| LauncherConfig::load(registry));
                let terminal = Behavior::load(registry)
                    .inspect_err(|err| tracing::warn!(%err, "the terminal setting is unreadable"))
                    .ok()
                    .map(|behavior| behavior.terminal);
                let _ = reply.send(Loaded { launcher, terminal });
            }
            Request::Save(change) => save(registry, &change.0, &change.1),
            Request::Join(early, told) => {
                let stored = until_it_works(|| LauncherConfig::load(registry));
                let mut now = stored.clone();
                now.join(&early);
                told(&now.taskbar_pinned);
                save(registry, &stored, &now);
            }
        }
    }
}

fn save(registry: &Registry, opened: &LauncherConfig, now: &LauncherConfig) {
    let mut tries = 1;
    while let Err(err) = persist_launcher_config(registry, opened, now) {
        if !matches!(err, RegistryError::Unavailable(_)) || tries == SAVE_TRIES {
            tracing::warn!(%err, "launcher write-back failed; reopen may show stale pins/recency");
            return;
        }
        std::thread::sleep(SAVE_AGAIN * 2u32.pow(tries));
        tries += 1;
        until_it_works(|| LauncherConfig::load(registry));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU8, Ordering};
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
        MenuStore::new(move || Ok(registry.clone()))
    }

    const LONG: Duration = Duration::from_secs(20);

    /// Slow, silent for a while, or being started again: the menu opens, and has it later.
    // Mutation check: wait without a limit; drop what comes late; give up when a read fails.
    #[test]
    fn a_menu_that_could_not_wait_for_its_pins_has_them_when_they_come() {
        for trouble in [HANGS, FAILS] {
            let (registry, state) = fake();
            state.store(trouble, Ordering::SeqCst);
            let (inbox, tx) = Inbox::new().expect("an inbox");
            let start = Instant::now();
            let loaded = store(&registry).load(Duration::from_millis(100), tx);
            assert_eq!(loaded, None);
            assert!(start.elapsed() < Duration::from_secs(5), "it waited");
            assert!(inbox.try_recv().is_none());
            state.store(ANSWERS, Ordering::SeqCst);
            let late = loop {
                assert!(start.elapsed() < LONG, "it never came");
                match inbox.try_recv() {
                    Some(LauncherMsg::ConfigCame(loaded)) => break loaded,
                    _ => std::thread::sleep(Duration::from_millis(5)),
                }
            };
            assert_eq!(late.launcher.pinned, ["stored"]);
        }
    }

    /// The registry is away for longer than a write is tried, as the bus dropped it: what the
    /// menus have saved meanwhile is written after that, in order.
    // Mutation check: count the tries while there is nothing to be read.
    #[test]
    fn saves_outlast_a_registry_that_is_away_for_long() {
        let (registry, state) = fake();
        let store = store(&registry);
        let (_inbox, tx) = Inbox::new().expect("an inbox");
        let opened = store.load(LONG, tx.clone()).expect("it answers").launcher;
        state.store(FAILS, Ordering::SeqCst);
        store.save(opened, config(&["stored", "first"]));
        store.save(config(&["stored", "first"]), config(&["second"]));
        let all = SAVE_AGAIN * 2u32.pow(SAVE_TRIES + 1);
        std::thread::sleep(all * 2);
        state.store(ANSWERS, Ordering::SeqCst);
        let next = store.load(LONG, tx).expect("it answers");
        assert_eq!(next.launcher.pinned, ["second"]);
    }

    /// The menu is gone at once, and the next one has what it has pinned.
    // Mutation check: write in the thread of the menu; do not try again; have each menu read
    // on its own.
    #[test]
    fn closing_does_not_wait_and_the_next_menu_reads_what_was_written() {
        for trouble in [ANSWERS, HANGS, FAILS] {
            let (registry, state) = fake();
            let store = store(&registry);
            let (_inbox, tx) = Inbox::new().expect("an inbox");
            let opened = store.load(LONG, tx.clone()).expect("it answers").launcher;
            state.store(trouble, Ordering::SeqCst);
            let start = Instant::now();
            store.save(opened, config(&["stored", "new"]));
            assert!(start.elapsed() < Duration::from_secs(1), "it waited");
            let back = Arc::clone(&state);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                back.store(ANSWERS, Ordering::SeqCst);
            });
            let next = store.load(LONG, tx).expect("it answers");
            assert_eq!(next.launcher.pinned, ["stored", "new"], "{trouble}");
        }
    }

    /// Two menus that closed while the registry hung: nothing they did is lost, nor what is
    /// stored.
    // Mutation checks: save without what is stored; drop it; tell the bar only the early pins.
    #[test]
    fn what_menus_did_without_the_stored_settings_is_added_to_them() {
        let (registry, state) = fake();
        let store = store(&registry);
        let (_inbox, tx) = Inbox::new().expect("an inbox");
        state.store(HANGS, Ordering::SeqCst);
        let (told, bar) = mpsc::channel();
        for id in ["one", "two"] {
            let told = told.clone();
            let early = LauncherConfig {
                taskbar_pinned: vec![id.to_string()],
                recency: [("app".to_string(), (1, 1))].into(),
                ..config(&[id])
            };
            store.join(early, move |pins| {
                let _ = told.send(pins.to_vec());
            });
        }
        state.store(ANSWERS, Ordering::SeqCst);
        let next = store.load(LONG, tx).expect("it answers").launcher;
        assert_eq!(next.pinned, ["stored", "one", "two"]);
        assert_eq!(next.recency["app"], (2, 2));
        assert_eq!(bar.try_iter().last().expect("told"), ["one", "two"]);
    }
}
