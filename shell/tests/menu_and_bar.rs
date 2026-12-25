//! The real Start menu as the bar has it opened and closed, in a compositor of its own. It has
//! its own process, as both the display and the bus come from the environment.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use icedtea_harness::Compositor;
use icedtea_registry::{Store, service};
use icedtea_registry_schema::schema;
use icedtea_shell::app_icon::IconWorker;
use icedtea_shell::launcher_view::supervise;
use icedtea_shell::panel::{LauncherCtl, Msg};
use icedtea_ui::icons::IconTheme;
use icedtea_ui::icons::desktop::AppIcons;
use icedtea_ui::view::Inbox;

/// The bar looks up again which apps its pins are when a menu opens and when it has closed, as
/// some may be installed or gone.
// Mutation checks: leave out either; never drop the menu's `Listening`.
#[test]
fn the_bar_looks_its_pins_up_as_a_menu_opens_and_closes() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    let dir = tempfile::tempdir().expect("a directory");
    let display = dir.path().join("display");
    // SAFETY: no other thread of this process is there yet but the one that reads the output of
    // the bus daemon, which reads no variable.
    unsafe {
        std::env::set_var("DBUS_SESSION_BUS_ADDRESS", &bus.address);
        std::env::set_var("WAYLAND_DISPLAY", &display);
    }
    let compositor = Compositor::spawn();
    std::os::unix::fs::symlink(compositor.socket_path(), &display).expect("a link");
    let memory = Arc::new(Mutex::new(Store::in_memory(schema()).expect("a store")));
    let (changes, emitted) = crossbeam_channel::unbounded();
    let _served = service::spawn(memory, emitted, changes).expect("the registry");

    let (inbox, bar) = Inbox::new().expect("an inbox");
    let (ctl, asked) = mpsc::channel();
    let icons = IconWorker::new(|| {
        AppIcons::new(
            Vec::new(),
            IconTheme::with_name_and_roots("none", Vec::new()),
        )
    });
    std::thread::spawn(move || supervise(asked, bar, "top".to_string(), icons));
    // How often it looks until it has, and then for a while, and whether a menu has closed.
    let looks = || {
        let (mut looks, mut has_closed) = (0, false);
        let mut end = Instant::now() + Duration::from_secs(20);
        while Instant::now() < end {
            match inbox.try_recv() {
                Some(Msg::TaskbarPinsChanged(_)) => {
                    looks += 1;
                    end = end.min(Instant::now() + Duration::from_secs(1));
                }
                Some(Msg::LauncherClosed(_)) => has_closed = true,
                _ => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        (looks, has_closed)
    };
    assert_eq!(looks(), (1, false), "what is stored");
    ctl.send(LauncherCtl::Open(1)).expect("it goes on");
    assert_eq!(looks(), (1, false), "it opens");
    ctl.send(LauncherCtl::Close).expect("it goes on");
    assert_eq!(looks(), (1, true), "it closes");

    // What a menu has open goes with it. There may be a little more for a moment.
    let open = || std::fs::read_dir("/proc/self/fd").expect("proc").count();
    let had = open();
    for number in 2..10 {
        ctl.send(LauncherCtl::Open(number)).expect("it goes on");
        looks();
        ctl.send(LauncherCtl::Close).expect("it goes on");
        looks();
    }
    let end = Instant::now() + Duration::from_secs(10);
    while open() > had && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        open() <= had,
        "{} descriptors, and {had} after one menu",
        open()
    );
}
