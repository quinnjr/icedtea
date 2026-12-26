//! Which layer surface gets what is typed ahead for the start menu, and when nothing is held for
//! it. The test is the shell here, by its name on the bus. `shell/tests/typed_ahead.rs` has the
//! real one.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_compositor::dbus::DbCommand;
use icedtea_contract::{Event, LAUNCHER_NAMESPACE, SHELL_BUS_NAME};
use icedtea_harness::{
    Compositor, LayerPanelClient, SessionLockClient, ShortcutsInhibitClient, TestClient,
    VirtualKeyboardClient, VirtualPointerClient,
};
use icedtea_registry::{Registry, Store};
use icedtea_registry_schema::keybindings::{self, KeyCombo, START_MENU};

const A: u32 = 30;
const B: u32 = 48;
const CTRL: u32 = 29;
const SPACE: u32 = 57;
const SUPER: u32 = 125;
const LEFT: u32 = 0x110;

struct Desktop {
    keyboard: VirtualKeyboardClient,
    window: TestClient,
    compositor: Compositor,
}

impl Desktop {
    fn type_keys(&mut self, keys: &[u32]) {
        for key in keys {
            self.keyboard.key_press(*key);
        }
        self.keyboard.pump();
        self.compositor.settle();
    }

    /// What the window was told of since the last time.
    fn heard(&mut self) -> Vec<u32> {
        self.window.pump_checked();
        let all = self.window.keys_pressed().to_vec();
        std::thread_local!(static SEEN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) });
        all[SEEN.replace(all.len())..].to_vec()
    }

    fn map(&self, namespace: &str, is_sandboxed: bool) -> LayerPanelClient {
        let socket = &self.compositor.socket;
        let mut menu = LayerPanelClient::map_for(socket, namespace, is_sandboxed);
        assert!(menu.wait_until(LayerPanelClient::panel_has_keyboard));
        self.compositor.settle();
        menu.pump();
        menu
    }

    fn unmap(&mut self, menu: LayerPanelClient) {
        drop(menu);
        assert!(self.window.wait_until(TestClient::toplevel_has_keyboard));
        self.compositor.settle();
    }
}

/// The keys are for a surface of the shell's process that is outside of any sandbox and says that
/// it is the menu, and for no other. Without a shell none are held, nor on a locked screen, nor for
/// a menu that goes. They do not wait for ever.
// Mutation checks: go by the name alone, or by the process alone; take one in a sandbox; hold
// without a shell; do not hear that it went; hold for a menu that is there; hold for a chord not at
// all; hold for ever; hold for one that was closed before it came; keep what was held for a click.
#[test]
fn what_is_typed_ahead_is_for_the_shells_menu_alone() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    private_bus::point_session_bus_at(&bus.address);
    let store = Store::in_memory(icedtea_registry_schema::schema()).expect("a store");
    let registry = Registry::direct(Arc::new(Mutex::new(store)));
    let ours = registry.clone();
    let hold = Duration::from_secs(3);
    let compositor = Compositor::spawn_with(move |state| {
        let (tx, rx) = crossbeam_channel::unbounded();
        state.set_config_reload_sender(tx);
        state.set_config_reload_receiver(rx);
        state.registry = Some(ours);
        state.set_start_menu_hold(hold);
    });
    // The service has none of the events, which are for the test.
    let (_events, no_events) = crossbeam_channel::unbounded();
    let (_service, _emitter) = icedtea_compositor::dbus::spawn_service(
        no_events,
        compositor.commands.clone(),
        crossbeam_channel::never(),
        compositor.wake_handle(),
    );
    let mut it = Desktop {
        keyboard: VirtualKeyboardClient::spawn(&compositor.socket),
        window: TestClient::map_decorated_toplevel(&compositor.socket, "a", "A"),
        compositor,
    };
    let mut pointer = VirtualPointerClient::spawn(&it.compositor.socket);
    assert!(it.window.wait_until(TestClient::toplevel_has_keyboard));

    it.type_keys(&[SUPER, A]);
    assert_eq!(it.heard(), [SUPER, A], "there is no shell");

    let shell = icedtea_bus::Connection::session().expect("the bus");
    shell.request_name(SHELL_BUS_NAME).expect("the name");
    let has_heard = || std::thread::sleep(Duration::from_millis(500));
    has_heard();

    it.type_keys(&[SUPER, A, B]);
    assert_eq!(it.heard(), [SUPER], "they are held");
    let mut menu = it.map(LAUNCHER_NAMESPACE, false);
    assert_eq!(menu.keys_pressed(), [A, B]);
    it.type_keys(&[A]);
    menu.pump();
    assert_eq!(menu.keys_pressed(), [A, B, A], "and then those that follow");

    // It is there, so this is to close it.
    it.type_keys(&[SUPER]);
    it.unmap(menu);
    it.type_keys(&[A]);
    assert_eq!(it.heard(), [A], "the menu is closed");

    // None of these is the menu, though they have the keyboard.
    it.type_keys(&[SUPER, A]);
    for (namespace, is_sandboxed) in [(LAUNCHER_NAMESPACE, true), ("icedtea-shell", false)] {
        let mut other = it.map(namespace, is_sandboxed);
        it.type_keys(&[B]);
        other.pump();
        assert_eq!(other.keys_pressed(), [0; 0], "{namespace} {is_sandboxed}");
        it.unmap(other);
    }
    let menu = it.map(LAUNCHER_NAMESPACE, false);
    assert_eq!(menu.keys_pressed(), [A, B, B], "it comes after them");
    it.unmap(menu);
    assert_eq!(it.heard(), [SUPER]);

    // The menu never comes. When it does, the user no longer thinks of that.
    let start = Instant::now();
    it.type_keys(&[SUPER, A]);
    while it.heard().last() != Some(&B) {
        assert!(start.elapsed() < hold * 4, "they are held for ever");
        std::thread::sleep(Duration::from_millis(50));
        it.type_keys(&[B]);
    }
    assert!(start.elapsed() >= hold, "{:?}", start.elapsed());
    let menu = it.map(LAUNCHER_NAMESPACE, false);
    assert_eq!(menu.keys_pressed(), [0; 0], "it is late");
    it.unmap(menu);

    // Closed before it came. What is typed for the one after that is not for this one.
    it.heard();
    it.type_keys(&[SUPER, A, SUPER, SUPER, B]);
    assert_eq!(it.heard(), [SUPER, SUPER, B]);
    let menu = it.map(LAUNCHER_NAMESPACE, false);
    assert_eq!(menu.keys_pressed(), [0; 0]);
    it.unmap(menu);

    let click = |pointer: &mut VirtualPointerClient| {
        for is_pressed in [true, false] {
            pointer.button(LEFT, is_pressed);
            pointer.frame();
        }
        pointer.pump();
    };
    it.heard();
    let window = it.compositor.snapshot().windows[0].geometry;
    let (width, height) = it.compositor.output_size();
    let (x, y) = (f64::from(window.x + 60), f64::from(window.y + 60));
    pointer.motion_absolute(x, y, width as u32, height as u32);
    pointer.frame();
    pointer.pump();
    it.type_keys(&[SUPER, A]);
    click(&mut pointer);
    it.compositor.settle();
    it.type_keys(&[B]);
    assert_eq!(it.heard(), [SUPER, B], "a click");
    let menu = it.map(LAUNCHER_NAMESPACE, false);
    assert_eq!(menu.keys_pressed(), [0; 0], "a click");
    it.unmap(menu);

    let chord = KeyCombo {
        modifiers: vec!["CTRL".to_string()],
        key: "KEY_space".to_string(),
    };
    keybindings::set(&registry, START_MENU, &chord).expect("it is set");
    it.compositor.send(DbCommand::ReloadConfig);
    let is_reloaded = |event: &Event| matches!(event, Event::ConfigReloaded(_));
    it.compositor.wait_event(is_reloaded);
    it.keyboard.key_down(CTRL);
    it.keyboard.key_down(SPACE);
    it.type_keys(&[A]);
    it.keyboard.key_up(SPACE);
    it.keyboard.key_up(CTRL);
    it.type_keys(&[B]);
    assert_eq!(it.heard(), [CTRL], "a chord");
    let menu = it.map(LAUNCHER_NAMESPACE, false);
    assert_eq!(menu.keys_pressed(), [A, B], "a chord");
    it.unmap(menu);
    let ask = |it: &mut Desktop| {
        it.keyboard.key_down(CTRL);
        it.keyboard.key_press(SPACE);
        it.keyboard.key_up(CTRL);
        it.keyboard.pump();
        it.compositor.settle();
    };

    // Whatever was held is not for whoever comes after the lock.
    it.heard();
    ask(&mut it);
    it.type_keys(&[A]);
    let mut locker = SessionLockClient::spawn(&it.compositor.socket);
    locker.lock();
    assert!(locker.wait_locked());
    let before = locker.key_events();
    ask(&mut it);
    it.type_keys(&[B]);
    assert!(
        locker.key_events() >= before + 2,
        "the lock screen has them"
    );
    locker.unlock();
    it.compositor
        .wait_event(|event| *event == Event::SessionLockChanged(false));
    it.type_keys(&[A]);
    assert_eq!(it.heard(), [CTRL, A], "after the lock");
    // The lock closed what was on its way. So this opens it, the next one closes it, and it is
    // open again after that.
    ask(&mut it);
    let menu = it.map(LAUNCHER_NAMESPACE, false);
    ask(&mut it);
    it.unmap(menu);
    ask(&mut it);
    it.type_keys(&[A]);
    let menu = it.map(LAUNCHER_NAMESPACE, false);
    assert_eq!(menu.keys_pressed(), [A], "after the lock");
    it.unmap(menu);

    let mut holder = ShortcutsInhibitClient::spawn(&it.compositor.socket);
    assert!(holder.wait_until(ShortcutsInhibitClient::has_input_serial));
    holder.inhibit();
    it.compositor
        .wait_event(|event| *event == Event::ShortcutsInhibited(true));
    let before = holder.key_events();
    ask(&mut it);
    it.type_keys(&[A]);
    assert!(holder.wait_until(|it| it.key_events() == before + 6));
    holder.destroy();
    drop(holder);
    assert!(it.window.wait_until(TestClient::toplevel_has_keyboard));

    // The shell is gone, and whoever has its name now is another process.
    it.heard();
    drop(shell);
    has_heard();
    ask(&mut it);
    it.type_keys(&[A]);
    assert_eq!(it.heard(), [CTRL, A], "the shell is gone");
}
