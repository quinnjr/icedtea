//! The Start menu's store against the real registry service, on a bus of its own.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_registry::{Registry, Store, limits::MAX_LIST_LEN, service};
use icedtea_registry_schema::{LauncherConfig, schema};
use icedtea_shell::launcher::menu_store::{Loaded, MenuStore, Saving};
use icedtea_shell::launcher_view::LauncherMsg;
use icedtea_ui::view::Inbox;

fn wait_for<T>(what: &str, mut get: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(got) = get() {
            return got;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn open(store: &MenuStore) -> (Loaded, Inbox<LauncherMsg>) {
    let (inbox, tx) = Inbox::new().expect("an inbox");
    let loaded = wait_for("no pins", || store.load(tx.clone()));
    while inbox.try_recv().is_some() {}
    (loaded, inbox)
}

/// Too many pins are refused each time. They go, and nothing else does: not what was changed
/// with them, nor what is changed later. The user hears of it once. What others change is there
/// in the open menu and in the next.
// Mutation checks: carry no kind of error over the bus; keep what is refused; end with the first
// that is; tell nobody, or each menu; do not watch the registry.
#[test]
fn a_change_that_the_registry_refuses_goes_alone() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    // SAFETY: no other thread of this process is there yet but the one that reads the output of
    // the bus daemon, which reads no variable.
    unsafe { std::env::set_var("DBUS_SESSION_BUS_ADDRESS", &bus.address) };
    let memory = Arc::new(Mutex::new(Store::in_memory(schema()).expect("a store")));
    let (changes, emitted) = crossbeam_channel::unbounded();
    let _served = service::spawn(memory, emitted, changes).expect("the registry");
    let registry = Registry::connect().expect("the registry");
    let stored = || LauncherConfig::load(&registry).expect("load");

    let store = MenuStore::new(Registry::connect_in_time, |_| {});
    for is_open in [true, false] {
        let (menu, inbox) = open(&store);
        let mut now = menu.launcher.clone();
        now.pinned = (0..=MAX_LIST_LEN).map(|i| format!("app{i}")).collect();
        now.taskbar_pinned.push(format!("bar{is_open}"));
        let inbox = is_open.then_some(inbox);
        store.save(&menu.launcher, &now);
        wait_for("the rest is not saved", || {
            (stored().taskbar_pinned == now.taskbar_pinned).then_some(())
        });
        let saving = match inbox {
            Some(inbox) => wait_for("nobody is told", || match inbox.try_recv() {
                Some(LauncherMsg::Saving(saving)) => Some(saving),
                _ => None,
            }),
            None => wait_for("nobody is told", || {
                let (next, _) = open(&store);
                (next.saving != Saving::Works).then_some(next.saving)
            }),
        };
        let Saving::Refused(why) = saving else {
            panic!("{saving:?}");
        };
        assert!(why.contains("limit exceeded"), "{why}");
        let (next, _inbox) = open(&store);
        assert_eq!(next.saving, Saving::Works, "it is said again");
        assert_eq!(next.launcher.taskbar_pinned, now.taskbar_pinned);
        assert!(next.launcher.pinned.is_empty(), "it is still there");

        let mut later = next.launcher.clone();
        later.recency.insert(format!("app{is_open}"), (1, 1));
        store.save(&next.launcher, &later);
        wait_for("it is never saved", || {
            (stored().recency == later.recency).then_some(())
        });
    }

    let (menu, inbox) = open(&store);
    let mut theirs = stored();
    theirs.pinned = vec!["theirs".to_string()];
    theirs.save(&registry).expect("save");
    let heard = wait_for("the open menu does not hear of it", || {
        match inbox.try_recv() {
            Some(LauncherMsg::StoreChanged(heard)) => Some(heard),
            _ => None,
        }
    });
    assert_eq!(*heard, (menu.launcher, theirs.clone()));
    wait_for("the next menu does not have it", || {
        (open(&store).0.launcher.pinned == theirs.pinned).then_some(())
    });
}

/// The registry daemon is not there: not yet, or not any more. The menu says that what is changed
/// in it is not saved, whether what is stored was ever read or not, until it is saved.
// Mutation checks: say it only of what was read before; do not say it to a menu that opens later.
#[test]
fn a_menu_says_that_there_is_no_registry_to_save_in() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    // SAFETY: as above.
    unsafe { std::env::set_var("DBUS_SESSION_BUS_ADDRESS", &bus.address) };
    let memory = Arc::new(Mutex::new(Store::in_memory(schema()).expect("a store")));
    let direct = Registry::direct(Arc::clone(&memory));
    let serve = || {
        let (changes, emitted) = crossbeam_channel::unbounded();
        service::spawn(Arc::clone(&memory), emitted, changes).expect("the registry")
    };
    let news = |inbox: &Inbox<LauncherMsg>| {
        wait_for("nobody is told", || match inbox.try_recv() {
            Some(LauncherMsg::Saving(saving)) => Some(saving),
            _ => None,
        })
    };
    let pins = |ids: &[&str]| LauncherConfig {
        pinned: ids.iter().map(ToString::to_string).collect(),
        ..LauncherConfig::default()
    };
    let is_stored = |config: &LauncherConfig| {
        let stored = LauncherConfig::load(&direct).expect("load");
        (stored == *config).then_some(())
    };

    let store = MenuStore::new(Registry::connect_in_time, |_| {});
    let (inbox, tx) = Inbox::new().expect("an inbox");
    assert_eq!(store.load(tx), None);
    store.join(&pins(&["early"]));
    assert_eq!(news(&inbox), Saving::Fails);
    let (later, tx) = Inbox::new().expect("an inbox");
    assert_eq!(store.load(tx), None);
    assert_eq!(news(&later), Saving::Fails);
    let served = serve();
    assert_eq!(news(&later), Saving::Works);
    wait_for("it is never saved", || is_stored(&pins(&["early"])));

    let name = icedtea_registry::REGISTRY_BUS_NAME;
    assert!(served.release_name(name).expect("release"));
    let (menu, inbox) = open(&store);
    store.save(&menu.launcher, &pins(&["early", "late"]));
    assert_eq!(news(&inbox), Saving::Fails);
    served.request_name(name).expect("request");
    assert_eq!(news(&inbox), Saving::Works);
    wait_for("it is never saved", || is_stored(&pins(&["early", "late"])));
}
