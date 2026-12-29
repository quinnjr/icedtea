//! Where the icons of the notification area are, kept in the registry.
//!
//! One thread reads and writes it, so that the bar waits for nothing. It sleeps until the user
//! has moved an icon or the registry tells of a change. What cannot be written is tried again,
//! and what is moved meanwhile goes with it.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};

use icedtea_registry::bus::backoff;
use icedtea_registry::{Registry, RegistryError};
use icedtea_registry_schema::tray::{Places, ROOT};

enum Event {
    /// The registry has others, maybe.
    Changed,
    Moved(Places),
}

/// The way to it.
#[derive(Clone)]
pub struct TrayStore(Sender<Event>);

impl TrayStore {
    /// `tell` is given the places at first, and whenever anyone else has changed them; it says
    /// whether anyone still listens.
    pub fn new(
        connect: impl Fn() -> Result<Registry, RegistryError> + Send + 'static,
        tell: impl Fn(Places) -> bool + Send + 'static,
    ) -> TrayStore {
        let (events, inbox) = channel();
        let news = events.clone();
        let thread = std::thread::Builder::new().name("tray-store".into());
        if let Err(err) = thread.spawn(move || follow(&connect, &news, &inbox, &tell)) {
            tracing::error!(%err, "the icons of the bar are where they are at first");
        }
        TrayStore(events)
    }

    /// The user has moved an icon.
    pub fn save(&self, places: Places) {
        let _ = self.0.send(Event::Moved(places));
    }
}

fn follow(
    connect: &impl Fn() -> Result<Registry, RegistryError>,
    news: &Sender<Event>,
    inbox: &Receiver<Event>,
    tell: &impl Fn(Places) -> bool,
) {
    let mut registry = None;
    let mut unsaved: Option<Places> = None;
    let mut told = None;
    let mut is_old = true;
    let mut failures = 0;
    loop {
        let done = work(connect, news, &mut registry, &unsaved, is_old);
        let next = match done {
            Ok(stored) => {
                failures = 0;
                is_old = false;
                // The bar has what it was moved to already.
                if let Some(saved) = unsaved.take() {
                    told = Some(saved);
                }
                if let Some(stored) = stored
                    && told.as_ref() != Some(&stored)
                {
                    told = Some(stored.clone());
                    if !tell(stored) {
                        return;
                    }
                }
                inbox.recv().map_err(|_| RecvTimeoutError::Disconnected)
            }
            Err(err) => {
                if failures == 0 {
                    tracing::warn!(%err, "the places of the bar's icons; trying again");
                }
                let pause = backoff(failures);
                failures += 1;
                inbox.recv_timeout(pause)
            }
        };
        let mut next = match next {
            Ok(event) => Some(event),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        while let Some(event) = next {
            match event {
                Event::Changed => is_old = true,
                Event::Moved(places) => unsaved = Some(places),
            }
            next = inbox.try_recv().ok();
        }
    }
}

/// Write what is not saved, and read what may be old.
fn work(
    connect: &impl Fn() -> Result<Registry, RegistryError>,
    news: &Sender<Event>,
    registry: &mut Option<Registry>,
    unsaved: &Option<Places>,
    is_old: bool,
) -> Result<Option<Places>, RegistryError> {
    if registry.is_none() {
        let new = connect()?;
        let news = news.clone();
        // Before it is read, so that nothing is missed in between.
        new.watch(ROOT.to_string(), move |_, _| {
            let _ = news.send(Event::Changed);
        })?;
        *registry = Some(new);
    }
    let Some(registry) = registry else {
        return Ok(None);
    };
    if let Some(places) = unsaved {
        places.save(registry)?;
        return Ok(None);
    }
    if is_old {
        return Places::load(registry).map(Some);
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use icedtea_registry_schema::tray::{BAR, BEHIND};

    use super::*;

    fn places(bar: &[&str], behind: &[&str]) -> Places {
        let list = |names: &[&str]| names.iter().map(ToString::to_string).collect();
        Places::from_lists(list(bar), list(behind))
    }

    /// The bar is told of what is stored, and not of what it has moved itself. That is written
    /// once it can be, and both lists at once.
    // Mutation checks: give up after a failure; tell of what was saved; do not read at first.
    #[test]
    fn what_is_moved_is_stored_once_it_can_be() {
        let store = icedtea_registry::Store::in_memory(icedtea_registry_schema::schema());
        let store = Arc::new(Mutex::new(store.expect("a store")));
        let direct = Registry::direct(store.clone());
        let first = places(&["battery"], &["sound", "network", "bluetooth"]);
        first.save(&direct).expect("saved");

        let fails = Arc::new(AtomicBool::new(true));
        let is_failing = fails.clone();
        let (told, tells) = channel();
        let connect = move || {
            let is_failing = is_failing.clone();
            Ok(Registry::direct_failing(store.clone(), move |_, _| {
                is_failing.load(Ordering::SeqCst)
            }))
        };
        let moved = TrayStore::new(connect, move |places| told.send(places).is_ok());
        let wait = Duration::from_secs(20);
        assert!(tells.recv_timeout(Duration::from_millis(300)).is_err());
        fails.store(false, Ordering::SeqCst);
        assert_eq!(tells.recv_timeout(wait).expect("told"), first);

        fails.store(true, Ordering::SeqCst);
        let last = places(&["sound", "bluetooth"], &["network", "battery"]);
        moved.save(places(&["network"], &["sound"]));
        moved.save(last.clone());
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(Places::load(&direct).expect("load"), first);
        fails.store(false, Ordering::SeqCst);
        let deadline = std::time::Instant::now() + wait;
        while Places::load(&direct).expect("load") != last {
            assert!(std::time::Instant::now() < deadline, "it is not stored");
            std::thread::sleep(Duration::from_millis(20));
        }
        let is_there = |path: &str| direct.get(path).is_ok();
        assert!(is_there(BAR) && is_there(BEHIND));
        assert!(tells.recv_timeout(Duration::from_millis(200)).is_err());
    }
}
