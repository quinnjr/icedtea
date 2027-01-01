//! `icedtea-files [folder]…`: a window on each folder, or on the user's home.
//!
//! Each window has a thread and a loop of its own. This one waits for what others ask, and ends
//! with the last window.

use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use icedtea_desktop_entry::user_dirs::UserDirs;
use icedtea_files::app;
use icedtea_files::core::{Msg, State};
use icedtea_files::kept::Keeper;
use icedtea_files::places::{home_and_config, of_user};
use icedtea_files::single::{self, Door, Event, Start, folders_from_args};
use icedtea_files::style::Look;
use icedtea_registry::Registry;
use icedtea_registry_schema::loading::{in_background, until_it_works};
use icedtea_ui::icons::heap;
use icedtea_ui::view::{Inbox, InboxSender};

/// How long the first window waits to know what it is to look like.
const LOOK_WAITS: Duration = Duration::from_secs(3);

/// How long what was set last may take to be stored once there is no window any more.
const LAST_WAIT: Duration = Duration::from_secs(2);

/// What all windows have in common.
#[derive(Clone, Default)]
struct Shared(Arc<Mutex<Inside>>);

#[derive(Default)]
struct Inside {
    look: Look,
    windows: Vec<InboxSender<Msg>>,
}

impl Shared {
    fn inside(&self) -> std::sync::MutexGuard<'_, Inside> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set_look(&self, look: Look) {
        icedtea_ui::icons::choose_theme(look.icons.as_deref());
        self.inside().look = look.clone();
        self.tell(&Msg::Look(look));
    }

    /// Have `state` as all windows are, and `window` hear of what changes.
    fn join(&self, state: &mut State, window: InboxSender<Msg>) {
        let mut inside = self.inside();
        state.look = inside.look.clone();
        inside.windows.push(window);
    }

    /// Have all windows hear of `msg`.
    fn tell(&self, msg: &Msg) {
        let windows = &mut self.inside().windows;
        windows.retain(|window| window.send(msg.clone()).is_ok());
    }
}

fn main() {
    icedtea_ui::icons::helper::enter();
    // Pictures are decoded elsewhere, but come as large as they are drawn. What it takes to sort a
    // large folder is in many small pieces.
    let gives_back = heap::give_large_back();
    let failed = heap::keep_small();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    if !gives_back {
        tracing::warn!("the C library keeps the large pieces of memory that are freed");
    }
    for failed in failed {
        tracing::warn!("this process keeps more memory than it uses: {failed}");
    }

    let (home, config) = home_and_config();
    let here = std::env::current_dir().unwrap_or_else(|_| home.clone());
    let folders = folders_from_args(std::env::args_os().skip(1), &here, &home);
    let (tx, events) = channel();
    let door = Door::new(tx);
    let found_by = match single::start(None, &folders, door.clone()) {
        Start::Windows(found_by) => found_by,
        Start::HandedOver => return,
    };
    let shared = Shared::default();
    let keeper = {
        let shared = shared.clone();
        Keeper::new(move |kept| shared.tell(&Msg::Kept(Arc::clone(kept))))
    };
    match icedtea_registry_schema::connect() {
        Ok(registry) => {
            let start = Instant::now();
            let known = keeper.follow(registry.clone());
            follow_look(&shared, registry);
            let left = LOOK_WAITS.saturating_sub(start.elapsed());
            if known.recv_timeout(left).is_err() {
                tracing::warn!("how the folders are shown has yet to be read");
            }
        }
        Err(err) => {
            tracing::warn!(%err, "cannot reach the registry; the windows have their usual look");
        }
    }
    if !door.open(folders) {
        tracing::error!("too many windows");
        return;
    }
    let places = of_user(&home, &UserDirs::read(&config, &home));
    for event in events {
        match event {
            Event::Open(folder) => {
                let state = State::new(home.clone(), places.clone(), folder, jiff::Zoned::now());
                open(state, &shared, &keeper, &door);
            }
            Event::Closed if door.shut() => break,
            Event::Closed => {}
        }
    }
    if !keeper.finish(LAST_WAIT) {
        tracing::warn!("what was set last in a window is not stored");
    }
    // A thread that reads from a disk that is gone does not hold this up.
    drop(found_by);
}

/// Have a window on a thread of its own.
fn open(state: State, shared: &Shared, keeper: &Keeper, door: &Door) {
    let (inbox, tx) = match Inbox::new() {
        Ok(pair) => pair,
        Err(err) => {
            tracing::error!(%err, "no window without an inbox");
            return door.closed();
        }
    };
    /// Also if the thread panics.
    struct Closes(Door);
    impl Drop for Closes {
        fn drop(&mut self) {
            self.0.closed();
        }
    }
    let closes = Closes(door.clone());
    let (shared, keeper) = (shared.clone(), keeper.clone());
    let window = move || {
        let _closes = closes;
        let mut state = state;
        shared.join(&mut state, tx.clone());
        // After that: what is set from now on it hears of.
        let _ = state.keep(keeper.kept());
        app::run(state, inbox, tx, keeper);
    };
    let thread = std::thread::Builder::new().name("files-window".into());
    if let Err(err) = thread.spawn(window) {
        tracing::error!(%err, "no thread for a window");
    }
}

/// Have the windows look as the user has set it, now and whenever that changes.
fn follow_look(shared: &Shared, registry: Registry) {
    let from = registry.clone();
    let loading = in_background(move || until_it_works(|| Look::load(&from)));
    match loading.recv_timeout(LOOK_WAITS) {
        Ok(look) => shared.set_look(look),
        Err(_) => tracing::warn!("what the windows look like has yet to be read"),
    }
    let shared = shared.clone();
    let read_again = {
        let registry = registry.clone();
        move || match Look::load(&registry) {
            Ok(look) => shared.set_look(look),
            Err(err) => tracing::warn!(%err, "cannot read what the windows look like"),
        }
    };
    let read_again = Arc::new(read_again);
    let watch = move || {
        until_it_works(|| {
            let (tx, changed) = channel();
            let watching = registry.watch("/org/icedtea".to_string(), move |_, _| {
                let _ = tx.send(());
            });
            // Read on this thread, as the one that tells of it is not to wait for the registry.
            if watching.is_ok() {
                read_again();
                while changed.recv().is_ok() {
                    while changed.recv_timeout(Duration::from_millis(20)).is_ok() {}
                    read_again();
                }
            }
            watching
        })
    };
    let thread = std::thread::Builder::new().name("files-look".into());
    if let Err(err) = thread.spawn(watch) {
        tracing::warn!(%err, "not told of a look that is changed");
    }
}
