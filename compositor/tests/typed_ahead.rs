//! Which layer surface gets what is typed ahead for the start menu, and when nothing is held for
//! it. The test is the shell here, by its name on the bus. `shell/tests/typed_ahead.rs` has the
//! real one.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::cell::Cell;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_compositor::dbus::DbCommand;
use icedtea_contract::{
    BAR_NAMESPACE, COMPOSITOR_BUS_NAME, COMPOSITOR_IFACE, COMPOSITOR_PATH, Event,
    LAUNCHER_NAMESPACE, SHELL_BUS_NAME, TRAY_NAMESPACE,
};
use icedtea_harness::{
    Compositor, InputMethodClient, LayerPanelClient, PopupSpec, SessionLockClient,
    ShortcutsInhibitClient, TestClient, TextInputClient, VirtualKeyboardClient,
    VirtualPointerClient,
};
use icedtea_registry::{Registry, Store};
use icedtea_registry_schema::keybindings::{self, KeyCombo, START_MENU};

const ESCAPE: u32 = 1;
const ENTER: u32 = 28;
const A: u32 = 30;
const B: u32 = 48;
const C: u32 = 46;
const CTRL: u32 = 29;
const SPACE: u32 = 57;
const SUPER: u32 = 125;
const LEFT: u32 = 0x110;

struct Desktop {
    keyboard: VirtualKeyboardClient,
    pointer: VirtualPointerClient,
    window: TestClient,
    /// How many of the window's keys were looked at.
    seen: Cell<usize>,
    /// The last event for the menu that was looked at.
    asked: Cell<u64>,
    compositor: Compositor,
    _service: icedtea_bus::Connection,
}

impl Desktop {
    /// With its service on the bus, as the compositor hears of the shell there.
    fn new(registry: &Registry, hold: Duration) -> Self {
        let registry = registry.clone();
        let compositor = Compositor::spawn_with(move |state| {
            let (tx, rx) = crossbeam_channel::unbounded();
            state.set_config_reload_sender(tx);
            state.set_config_reload_receiver(rx);
            state.registry = Some(registry);
            state.set_start_menu_hold(hold);
        });
        // The service has none of the events, which are for the test.
        let (_, no_events) = crossbeam_channel::unbounded();
        let (service, _) = icedtea_compositor::dbus::spawn_service(
            no_events,
            compositor.commands.clone(),
            crossbeam_channel::never(),
            compositor.wake_handle(),
        );
        let mut it = Self {
            keyboard: compositor.keyboard(),
            pointer: compositor.pointer(),
            window: TestClient::map_decorated_toplevel(&compositor.socket, "a", "A"),
            seen: Cell::new(0),
            asked: Cell::new(0),
            compositor,
            _service: service,
        };
        assert!(it.window.wait_until(TestClient::toplevel_has_keyboard));
        it
    }

    /// Ask for the menu and type until that is held, and then have the menu come and go.
    fn wait_for_shell(&mut self, shell: &icedtea_bus::Connection) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            self.heard();
            self.type_keys(&[SUPER, A]);
            if self.heard() == [SUPER] {
                break;
            }
            assert!(Instant::now() < deadline, "nothing is held");
            std::thread::sleep(Duration::from_millis(20));
        }
        let menu = self.map(LAUNCHER_NAMESPACE, false);
        self.answer(shell, true);
        self.unmap(menu);
    }

    /// The number of the event for the last press of the shortcut, which was not asked for yet.
    fn asked(&self) -> u64 {
        let before = self.asked.get();
        let deadline = Instant::now() + Duration::from_secs(60);
        while self.asked.get() == before {
            assert!(Instant::now() < deadline, "nobody asked for the menu");
            for it in self.compositor.events.try_iter() {
                let asks = [
                    Event::StartMenuRequested,
                    Event::TrayRequested,
                    Event::StartMenuDismissed,
                ];
                if asks.contains(&it.event) {
                    self.asked.set(it.seq);
                }
            }
        }
        self.asked.get()
    }

    /// The shell says so, and the compositor has heard it.
    fn say(&self, shell: &icedtea_bus::Connection, event: u64, is_open: bool) {
        shell
            .call_method(
                Some(COMPOSITOR_BUS_NAME),
                COMPOSITOR_PATH,
                Some(COMPOSITOR_IFACE),
                "StartMenuIs",
                &(event, is_open),
            )
            .expect("an answer");
        let _ = self.compositor.snapshot();
    }

    fn answer(&self, shell: &icedtea_bus::Connection, is_open: bool) {
        self.say(shell, self.asked(), is_open);
    }

    fn click(&mut self, (x, y): (i32, i32)) {
        let (width, height) = self.compositor.output_size();
        let (x, y) = (f64::from(x), f64::from(y));
        self.pointer
            .motion_absolute(x, y, width as u32, height as u32);
        self.pointer.frame();
        for is_pressed in [true, false] {
            self.pointer.button(LEFT, is_pressed);
            self.pointer.frame();
        }
        self.pointer.pump();
        self.compositor.settle();
    }

    /// The shortcut of the notification area.
    fn ask_for_tray(&mut self) {
        self.keyboard.key_down(SUPER);
        self.keyboard.key_press(B);
        self.keyboard.key_up(SUPER);
        self.keyboard.pump();
        self.compositor.settle();
    }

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
        let all = self.window.keys_pressed();
        all[self.seen.replace(all.len())..].to_vec()
    }

    fn map(&self, namespace: &str, has_context: bool) -> LayerPanelClient {
        let mut menu = if has_context {
            self.compositor.panel_in_a_context(namespace)
        } else {
            LayerPanelClient::map_for(&self.compositor.socket, namespace)
        };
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
/// it is the menu, and for no other, once the shell says that this is the one that was asked for. If
/// it says that it closed the menu they are for the window, once that has the keyboard. Without a
/// shell none are held, nor on a locked screen. They do not wait for ever.
// Mutation checks: go by the name alone, or by the process alone; take one in a sandbox; hold
// without a shell; do not hear that it went; hold for no menu that is there, or was closed before it
// came; hand over without an answer, or for an older one; send to whatever window has the keyboard;
// hold for a chord not at all; keep what was held for a click; drop it for a
// click on any layer, or not for one on the bar. When it is late: lose nothing of the rest; lose it
// for ever, or after a pause; go on losing it for the next Super, or once the window had what was
// held; give a window the rest because the menu closed; lose the release of what was
// pressed before.
#[test]
fn what_is_typed_ahead_is_for_the_shells_menu_alone() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    private_bus::point_session_bus_at(&bus.address);
    let store = Store::in_memory(icedtea_registry_schema::schema()).expect("a store");
    let registry = Registry::direct(Arc::new(Mutex::new(store)));
    when_the_menu_is_late(&registry);
    when_the_menu_goes_while_typing(&registry);
    when_it_is_the_notification_area(&registry);
    when_another_program_wants_the_keyboard(&registry);
    when_something_is_dragged_on_the_bar(&registry);
    when_an_input_method_has_the_keys(&registry);
    // For a machine that is slow by itself.
    let mut it = Desktop::new(&registry, Duration::from_secs(10));

    it.type_keys(&[SUPER, A]);
    assert_eq!(it.heard(), [SUPER, A], "there is no shell");

    let shell = icedtea_bus::Connection::session().expect("the bus");
    shell.request_name(SHELL_BUS_NAME).expect("the name");
    it.wait_for_shell(&shell);
    it.heard();

    it.type_keys(&[SUPER, A, B]);
    assert_eq!(it.heard(), [SUPER], "they are held");
    let mut menu = it.map(LAUNCHER_NAMESPACE, false);
    assert_eq!(menu.keys_pressed(), [0; 0], "it may be another one");
    it.answer(&shell, true);
    menu.pump();
    assert_eq!(menu.keys_pressed(), [A, B]);
    it.type_keys(&[A]);
    menu.pump();
    assert_eq!(menu.keys_pressed(), [A, B, A], "and then those that follow");

    // This closes it, and what follows is for the window.
    it.type_keys(&[SUPER, A]);
    it.answer(&shell, false);
    it.type_keys(&[B]);
    menu.pump();
    assert_eq!(menu.keys_pressed(), [A, B, A, SUPER], "it goes");
    it.unmap(menu);
    assert_eq!(it.heard(), [A, B], "the menu is closed");
    it.type_keys(&[A]);
    assert_eq!(it.heard(), [A], "the menu is closed");

    // None of these is the menu, though they have the keyboard.
    it.type_keys(&[SUPER, A]);
    for (namespace, has_context) in [(LAUNCHER_NAMESPACE, true), ("icedtea-shell", false)] {
        let mut other = it.map(namespace, has_context);
        it.type_keys(&[B]);
        other.pump();
        assert_eq!(other.keys_pressed(), [0; 0], "{namespace} {has_context}");
        it.unmap(other);
    }
    let mut menu = it.map(LAUNCHER_NAMESPACE, false);
    it.answer(&shell, true);
    menu.pump();
    assert_eq!(menu.keys_pressed(), [A, B, B], "it comes after them");
    it.unmap(menu);
    assert_eq!(it.heard(), [SUPER]);

    // Closed before it came.
    it.heard();
    it.type_keys(&[SUPER, A, SUPER, B]);
    assert_eq!(it.heard(), [SUPER]);
    it.answer(&shell, false);
    assert_eq!(it.heard(), [B]);

    // The shell has closed the menu for a popover of its own, and it is not gone yet. So this
    // opens the next one.
    let mut old = it.map(LAUNCHER_NAMESPACE, false);
    it.type_keys(&[SUPER, A]);
    old.pump();
    assert_eq!(old.keys_pressed(), [SUPER], "a menu that goes");
    it.unmap(old);
    it.type_keys(&[B]);
    assert_eq!(it.heard(), [0; 0], "a menu that goes");
    let mut menu = it.map(LAUNCHER_NAMESPACE, false);
    it.answer(&shell, true);
    menu.pump();
    assert_eq!(menu.keys_pressed(), [A, B], "a menu that goes");
    it.unmap(menu);
    assert_eq!(it.heard(), [0; 0], "a menu that goes");

    // A press on the bar closes one that has yet to come, and the shortcut opens the next. The
    // first may still show for a moment, and the shell say so.
    let on_bar = (100, it.compositor.output_size().1 - 100);
    let bar = LayerPanelClient::map_without_keyboard(&it.compositor.socket, BAR_NAMESPACE);
    it.type_keys(&[SUPER, A]);
    let first = it.asked();
    it.click(on_bar);
    it.type_keys(&[SUPER, B]);
    let mut old = it.map(LAUNCHER_NAMESPACE, false);
    it.say(&shell, first, true);
    it.type_keys(&[C]);
    old.pump();
    assert_eq!(old.keys_pressed(), [0; 0], "a press on the bar");
    it.unmap(old);
    assert_eq!(it.heard(), [SUPER, SUPER], "a press on the bar");
    let mut menu = it.map(LAUNCHER_NAMESPACE, false);
    it.answer(&shell, true);
    menu.pump();
    assert_eq!(menu.keys_pressed(), [B, C], "a press on the bar");
    it.unmap(menu);
    drop(bar);

    // They were typed into a window that has lost the keyboard since.
    it.heard();
    it.type_keys(&[SUPER, A]);
    let mut other = TestClient::map_decorated_toplevel(&it.compositor.socket, "b", "B");
    assert!(other.wait_until(TestClient::toplevel_has_keyboard));
    it.answer(&shell, false);
    other.pump_checked();
    assert_eq!(other.keys_pressed(), [0; 0], "another window");
    drop(other);
    assert!(it.window.wait_until(TestClient::toplevel_has_keyboard));
    assert_eq!(it.heard(), [SUPER], "another window");

    it.heard();
    let window = it.compositor.snapshot().windows[0].geometry;
    let on_window = (window.x + 60, window.y + 60);
    let on_layer = (100, it.compositor.output_size().1 - 100);
    for (layer, at, closes) in [
        (None, on_window, true),
        (Some(BAR_NAMESPACE), on_layer, true),
        (Some("icedtea-notifications"), on_layer, false),
    ] {
        let layer =
            layer.map(|name| LayerPanelClient::map_without_keyboard(&it.compositor.socket, name));
        it.type_keys(&[SUPER, A]);
        it.click(at);
        it.type_keys(&[B]);
        let event = it.asked();
        let (heard, kept): (&[u32], &[u32]) = if closes {
            (&[SUPER, B], &[])
        } else {
            (&[SUPER], &[A, B])
        };
        assert_eq!(it.heard(), heard, "a click at {at:?}");
        let mut menu = it.map(LAUNCHER_NAMESPACE, false);
        it.say(&shell, event, true);
        menu.pump();
        assert_eq!(menu.keys_pressed(), kept, "a click at {at:?}");
        it.unmap(menu);
        drop(layer);
    }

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
    let mut menu = it.map(LAUNCHER_NAMESPACE, false);
    it.answer(&shell, true);
    menu.pump();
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
    ask(&mut it);
    it.type_keys(&[A]);
    let mut menu = it.map(LAUNCHER_NAMESPACE, false);
    it.answer(&shell, true);
    menu.pump();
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
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        ask(&mut it);
        it.type_keys(&[A]);
        match it.heard()[..] {
            // The first is held yet if the shell went right after the last one was asked for.
            [CTRL, A] | [A] => break,
            [CTRL] | [] => {}
            ref other => panic!("{other:?}"),
        }
        assert!(Instant::now() < deadline, "there is no shell to hold for");
    }
}

/// The menu had the beginning of a word and the window gets nothing of the rest, until a pause. So
/// it is not for a menu that the user has closed: what follows is for the window then.
// Mutation checks: lose nothing; lose it whatever the surface was, or was closed by; hold for an
// Escape with a button held;
// forget the menu when the shell's name goes, or have it lose what is typed then;
// wait for the menu of the shell before though it has no keyboard, or do not though it has.
fn when_the_menu_goes_while_typing(registry: &Registry) {
    // Shorter than what the compositor sees as a pause.
    const PAUSE: Duration = Duration::from_millis(500);
    let shell = icedtea_bus::Connection::session().expect("the bus");
    shell.request_name(SHELL_BUS_NAME).expect("the name");
    let mut it = Desktop::new(registry, Duration::from_secs(10));
    it.wait_for_shell(&shell);
    let last_event = Cell::new(0);
    let open = |it: &mut Desktop| {
        it.type_keys(&[SUPER]);
        let menu = it.map(LAUNCHER_NAMESPACE, false);
        it.answer(&shell, true);
        it.heard();
        menu
    };
    let window = it.compositor.snapshot().windows[0].geometry;
    let on_window = (window.x + 60, window.y + 60);
    let on_menu = (100, it.compositor.output_size().1 - 100);

    for (before, press, is_lost) in [
        (&[A][..], None, true),
        (&[A, ENTER], None, false),
        (&[A, ESCAPE, B], None, false),
        (&[A], Some(on_menu), false),
        (&[A], Some(on_window), true),
    ] {
        let case = format!("{before:?} {press:?}");
        let menu = if press == Some(on_window) {
            // It is on its way yet, and has the keyboard for a moment.
            it.type_keys(&[SUPER]);
            it.click(on_window);
            it.asked();
            let menu = it.map(LAUNCHER_NAMESPACE, false);
            it.heard();
            menu
        } else {
            open(&mut it)
        };
        if press == Some(on_menu) {
            it.click(on_menu);
        }
        let start = Instant::now();
        for key in before {
            it.keyboard.key_press(*key);
        }
        it.keyboard.pump();
        let _ = it.compositor.snapshot();
        drop(menu);
        assert!(it.window.wait_until(TestClient::toplevel_has_keyboard));
        for key in [B, ENTER] {
            it.keyboard.key_press(key);
        }
        it.keyboard.pump();
        let is_steady = start.elapsed() < PAUSE;
        it.compositor.settle();
        let heard = it.heard();
        if !is_lost {
            // What follows Escape waits for the menu to go.
            let early = before.iter().skip_while(|key| **key != ESCAPE).skip(1);
            let all: Vec<u32> = early.chain(&[B, ENTER]).copied().collect();
            assert_eq!(heard, all, "{case}");
        } else if is_steady {
            assert_eq!(heard, [0; 0], "{case}");
        }
        std::thread::sleep(Duration::from_millis(700));
        it.type_keys(&[C]);
        assert_eq!(it.heard().last(), Some(&C), "{case}: a pause");
    }

    // Escape closes the menu, and what follows is for the window, but for another Escape right
    // after it.
    let mut menu = open(&mut it);
    let had = menu.keys_pressed().len();
    it.type_keys(&[C, ESCAPE, ESCAPE, A, B, ESCAPE]);
    menu.pump();
    assert_eq!(menu.keys_pressed()[had..], [C, ESCAPE]);
    assert_eq!(it.heard(), [0; 0], "Escape");
    it.unmap(menu);
    assert_eq!(it.heard(), [A, B, ESCAPE], "Escape");
    it.type_keys(&[ESCAPE, A]);
    assert_eq!(it.heard(), [ESCAPE, A], "there is no menu");

    // It is on its way yet. The shell closes it, and says so.
    it.type_keys(&[SUPER, C, ESCAPE, ESCAPE, A, ESCAPE]);
    let is_dismissed = |event: &&Event| **event == Event::StartMenuDismissed;
    let events: Vec<Event> = it
        .compositor
        .events
        .try_iter()
        .map(|it| {
            last_event.set(it.seq);
            it.event
        })
        .collect();
    assert_eq!(events.iter().filter(is_dismissed).count(), 1, "{events:?}");
    let mut menu = it.map(LAUNCHER_NAMESPACE, false);
    it.say(&shell, last_event.get(), false);
    it.type_keys(&[B]);
    menu.pump();
    assert_eq!(menu.keys_pressed(), [0; 0], "Escape before it is there");
    it.unmap(menu);
    assert_eq!(
        it.heard(),
        [SUPER, A, ESCAPE, B],
        "Escape before it is there"
    );

    // One for a popup of the menu closes that alone. A tooltip is none that has the keys.
    for has_grab in [true, false] {
        let mut menu = open(&mut it);
        it.click(on_menu);
        it.type_keys(&[C]);
        menu.pump();
        let serial = menu.last_pointer_serial().expect("a click");
        let popup = PopupSpec::new(50, 50);
        menu.open_popup(if has_grab { popup.grab(serial) } else { popup });
        let had = menu.keys_pressed().len();
        it.type_keys(&[ESCAPE, A]);
        menu.pump();
        let gets: &[u32] = if has_grab { &[ESCAPE, A] } else { &[ESCAPE] };
        assert_eq!(menu.keys_pressed()[had..], *gets, "a popup {has_grab}");
        it.unmap(menu);
        std::thread::sleep(Duration::from_millis(700));
        let after: &[u32] = if has_grab { &[] } else { &[A] };
        assert_eq!(it.heard(), after, "a popup {has_grab}");
    }

    // It may be on its way after any of these, and not after something else.
    for (first, is_held) in [
        (&[][..], false),
        (&[ENTER], false),
        (&[SPACE], false),
        (&[SPACE, C], true),
    ] {
        let mut menu = open(&mut it);
        if first.is_empty() {
            it.click(on_menu);
        }
        it.type_keys(first);
        menu.pump();
        let had = menu.keys_pressed().len();
        it.type_keys(&[ESCAPE, A]);
        menu.pump();
        let gets: &[u32] = if is_held { &[ESCAPE] } else { &[ESCAPE, A] };
        assert_eq!(menu.keys_pressed()[had..], *gets, "{first:?}, Escape");
        it.unmap(menu);
        it.heard();
    }

    // With a button held it ends a drag in the menu. The next one closes that, however soon.
    let mut menu = open(&mut it);
    it.click(on_menu);
    let had = menu.keys_pressed().len();
    for (is_pressed, keys) in [(true, &[C, ESCAPE][..]), (false, &[ESCAPE, A])] {
        it.pointer.button(LEFT, is_pressed);
        it.pointer.frame();
        it.pointer.pump();
        it.compositor.settle();
        it.type_keys(keys);
    }
    menu.pump();
    assert_eq!(
        menu.keys_pressed()[had..],
        [C, ESCAPE, ESCAPE],
        "Escape in a drag"
    );
    it.unmap(menu);
    assert_eq!(it.heard(), [A], "Escape in a drag");

    // After a pause, and in what is no menu.
    let menu = open(&mut it);
    it.type_keys(&[A]);
    std::thread::sleep(Duration::from_millis(700));
    it.unmap(menu);
    it.type_keys(&[B]);
    assert_eq!(it.heard(), [B], "a pause before it goes");
    let other = it.map("other", false);
    it.keyboard.key_press(A);
    it.keyboard.pump();
    let _ = it.compositor.snapshot();
    drop(other);
    assert!(it.window.wait_until(TestClient::toplevel_has_keyboard));
    it.type_keys(&[B]);
    assert_eq!(it.heard(), [B], "another surface");

    // The lock screen gets all of a password.
    let menu = open(&mut it);
    let mut locker = SessionLockClient::spawn(&it.compositor.socket);
    it.keyboard.key_press(A);
    it.keyboard.pump();
    locker.lock();
    assert!(locker.wait_locked());
    drop(menu);
    let _ = it.compositor.snapshot();
    let before = locker.key_events();
    it.type_keys(&[B]);
    assert!(locker.key_events() >= before + 2, "the lock screen");
    locker.unlock();
    it.compositor
        .wait_event(|event| *event == Event::SessionLockChanged(false));
    assert!(it.window.wait_until(TestClient::toplevel_has_keyboard));

    // The shell's name goes before the menu does. That has what is typed until it goes too, after
    // a pause as well. The compositor is told by the test, which knows then that it has heard it.
    let mut menu = open(&mut it);
    it.type_keys(&[A]);
    it.compositor.send(DbCommand::ShellIs(None));
    it.type_keys(&[B]);
    menu.pump();
    assert!(menu.keys_pressed().ends_with(&[A, B]), "it has no name");
    std::thread::sleep(Duration::from_millis(700));
    let start = Instant::now();
    it.keyboard.key_press(A);
    it.keyboard.pump();
    let _ = it.compositor.snapshot();
    menu.pump();
    assert!(menu.keys_pressed().ends_with(&[A, B, A]), "after a pause");
    drop(menu);
    assert!(it.window.wait_until(TestClient::toplevel_has_keyboard));
    for key in [B, ENTER] {
        it.keyboard.key_press(key);
    }
    it.keyboard.pump();
    let is_steady = start.elapsed() < PAUSE;
    it.compositor.settle();
    let heard = it.heard();
    assert!(
        !is_steady || heard.is_empty(),
        "the shell is gone: {heard:?}"
    );

    // The next shell says that its menu is closed, and that of the one before is there yet. The
    // window has its keys at once, or when that is gone if it has the keyboard.
    let next = std::process::id() + 1;
    for has_keyboard in [false, true] {
        it.compositor
            .send(DbCommand::ShellIs(Some(std::process::id())));
        let old = if has_keyboard {
            it.map(LAUNCHER_NAMESPACE, false)
        } else {
            LayerPanelClient::map_without_keyboard(&it.compositor.socket, LAUNCHER_NAMESPACE)
        };
        it.compositor.send(DbCommand::ShellIs(Some(next)));
        it.heard();
        it.type_keys(&[SUPER, A]);
        it.compositor.send(DbCommand::StartMenuIs {
            process: Some(next),
            event: it.asked(),
            is_open: false,
        });
        it.compositor.settle();
        let at_once: &[u32] = if has_keyboard { &[] } else { &[SUPER, A] };
        assert_eq!(it.heard(), at_once, "the next shell, {has_keyboard}");
        it.unmap(old);
        let after: &[u32] = if has_keyboard { &[A] } else { &[] };
        assert_eq!(it.heard(), after, "the next shell, {has_keyboard}");
    }

    // The next to ask for the name gets it.
    shell.release_name(SHELL_BUS_NAME).expect("the name");
}

/// Its surface has the rules of the menu, but stays when Enter chooses something in it.
// Mutation checks: take Enter for the end of it; have Escape for the menu alone, or for whichever
// surface was there first; take one for the other; take that of another process.
fn when_it_is_the_notification_area(registry: &Registry) {
    let shell = icedtea_bus::Connection::session().expect("the bus");
    shell.request_name(SHELL_BUS_NAME).expect("the name");
    let mut it = Desktop::new(registry, Duration::from_secs(10));
    it.wait_for_shell(&shell);
    it.heard();
    let open = |it: &mut Desktop| {
        it.ask_for_tray();
        let area = it.map(TRAY_NAMESPACE, false);
        it.answer(&shell, true);
        it.heard();
        area
    };

    // What is typed ahead is for it alone.
    it.ask_for_tray();
    it.type_keys(&[A]);
    let mut menu = LayerPanelClient::map_for(&it.compositor.socket, LAUNCHER_NAMESPACE);
    it.answer(&shell, true);
    menu.pump();
    assert_eq!(menu.keys_pressed(), [0; 0], "the menu is not it");
    it.unmap(menu);
    let mut area = it.map(TRAY_NAMESPACE, false);
    area.pump();
    assert_eq!(area.keys_pressed(), [A]);

    // Escape closes it, and what follows is for the window.
    it.heard();
    it.type_keys(&[ESCAPE, B]);
    area.pump();
    assert_eq!(area.keys_pressed(), [A, ESCAPE]);
    assert_eq!(it.heard(), [0; 0], "Escape");
    it.unmap(area);
    assert_eq!(it.heard(), [B], "Escape");

    // So it does on its way.
    it.ask_for_tray();
    it.asked();
    it.type_keys(&[C, ESCAPE, A]);
    it.answer(&shell, false);
    assert_eq!(it.heard(), [SUPER, A], "Escape before it is there");

    // It may go in the middle of a password, which is typed after Enter.
    let area = open(&mut it);
    for key in [ENTER, A] {
        it.keyboard.key_press(key);
    }
    it.keyboard.pump();
    let start = Instant::now();
    let _ = it.compositor.snapshot();
    drop(area);
    assert!(it.window.wait_until(TestClient::toplevel_has_keyboard));
    for key in [B, ENTER] {
        it.keyboard.key_press(key);
    }
    it.keyboard.pump();
    let is_steady = start.elapsed() < Duration::from_millis(500);
    it.compositor.settle();
    let heard = it.heard();
    assert!(!is_steady || heard.is_empty(), "{heard:?}");

    // The other may be late, once this one was asked for. It has the keyboard only when this one
    // goes, and before the window.
    std::thread::sleep(Duration::from_millis(700));
    it.heard();
    let menus = [LAUNCHER_NAMESPACE, TRAY_NAMESPACE];
    for (first, last) in [(0, 1), (1, 0)] {
        let case = format!("{} is late", menus[first]);
        for at in [first, last] {
            if menus[at] == TRAY_NAMESPACE {
                it.ask_for_tray();
            } else {
                it.type_keys(&[SUPER]);
            }
        }
        let mut wanted = it.map(menus[last], false);
        it.answer(&shell, true);
        let mut late = LayerPanelClient::map_for(&it.compositor.socket, menus[first]);
        it.compositor.settle();
        it.type_keys(&[A]);
        wanted.pump();
        late.pump();
        let keys = (wanted.keys_pressed(), late.keys_pressed());
        assert_eq!(keys, (&[A][..], &[][..]), "{case}");
        drop(wanted);
        assert!(
            late.wait_until(LayerPanelClient::panel_has_keyboard),
            "{case}"
        );
        // The end of a word that was for the other is for nobody.
        std::thread::sleep(Duration::from_millis(700));
        it.type_keys(&[A, ENTER]);
        late.pump();
        assert_eq!(late.keys_pressed(), [A, ENTER], "{case}");
        it.unmap(late);
        let heard = it.heard();
        assert!(
            !heard.contains(&A) && !heard.contains(&ENTER),
            "{case}: {heard:?}"
        );
    }

    shell.release_name(SHELL_BUS_NAME).expect("the name");
}

/// Escape with a button held that was pressed on the bar is for the bar, which hears of it before
/// the button is let go. The window has the keyboard again after that, and hears neither of the
/// press of the key nor of its release. Any other Escape is the window's.
// Mutation checks: have the window get the key, or its release; go by the name of the surface
// alone, or by any button that is held; tell the bar only of the next key; keep the keyboard there;
// have the window come back while the key is down.
fn when_something_is_dragged_on_the_bar(registry: &Registry) {
    let shell = icedtea_bus::Connection::session().expect("the bus");
    shell.request_name(SHELL_BUS_NAME).expect("the name");
    let mut it = Desktop::new(registry, Duration::from_secs(10));
    it.wait_for_shell(&shell);
    let on_bar = (100, it.compositor.output_size().1 - 100);
    let window = it.compositor.snapshot().windows[0].geometry;
    let on_window = (window.x + 60, window.y + 60);
    let hold = |it: &mut Desktop, (x, y): (i32, i32), is_pressed: bool| {
        let (width, height) = it.compositor.output_size();
        let (x, y) = (f64::from(x), f64::from(y));
        it.pointer
            .motion_absolute(x, y, width as u32, height as u32);
        it.pointer.button(LEFT, is_pressed);
        it.pointer.frame();
        it.pointer.pump();
        it.compositor.settle();
    };
    let key = |it: &mut Desktop, key: u32, is_down: bool| {
        if is_down {
            it.keyboard.key_down(key);
        } else {
            it.keyboard.key_up(key);
        }
        it.keyboard.pump();
        it.compositor.settle();
        it.window.pump_checked();
    };
    for (name, at, is_bars) in [
        (BAR_NAMESPACE, on_bar, true),
        ("icedtea-notifications", on_bar, false),
        (BAR_NAMESPACE, on_window, false),
    ] {
        let case = format!("{name} at {at:?}");
        let mut bar = LayerPanelClient::map_without_keyboard(&it.compositor.socket, name);
        assert!(it.window.wait_until(TestClient::toplevel_has_keyboard));
        it.type_keys(&[ESCAPE]);
        assert_eq!(it.heard(), [ESCAPE], "{case}: nothing is held");
        hold(&mut it, at, true);
        it.heard();
        let before = it.window.key_events();
        key(&mut it, ESCAPE, true);
        bar.pump();
        let expected: &[u32] = if is_bars { &[ESCAPE] } else { &[] };
        assert_eq!(bar.keys_pressed(), expected, "{case}");
        assert_eq!(it.window.toplevel_has_keyboard(), !is_bars, "{case}");
        if is_bars {
            // Also if a window comes, which is to have the keyboard after that.
            let other = TestClient::map_toplevel(&it.compositor.socket, "other", "other");
            it.compositor.settle();
            it.window.pump_checked();
            bar.pump();
            assert!(bar.panel_has_keyboard(), "{case}");
            assert!(!it.window.toplevel_has_keyboard(), "{case}");
            drop(other);
            it.compositor.settle();
            // It has the keyboard for this one key.
            key(&mut it, A, true);
            bar.pump();
            assert_eq!(bar.keys_pressed(), expected, "{case}");
            key(&mut it, A, false);
        }
        let before = if is_bars {
            it.window.key_events()
        } else {
            before
        };
        key(&mut it, ESCAPE, false);
        assert!(it.window.toplevel_has_keyboard(), "{case}");
        let count = if is_bars { 0 } else { 2 };
        assert_eq!(it.window.key_events(), before + count, "{case}");
        // One more is for the same press.
        if is_bars {
            key(&mut it, ESCAPE, true);
            key(&mut it, ESCAPE, false);
            bar.pump();
            assert_eq!(bar.keys_pressed(), [ESCAPE, ESCAPE], "{case}");
            assert_eq!(it.heard(), [0; 0], "{case}");
        }
        hold(&mut it, at, false);
        it.heard();
        it.type_keys(&[ESCAPE, A]);
        assert_eq!(it.heard(), [ESCAPE, A], "{case}: it was let go");
        bar.pump();
        assert!(!bar.panel_has_keyboard(), "{case}");
    }

    // Whatever comes on screen meanwhile, the window is not told of a key that is down.
    let bar = LayerPanelClient::map_without_keyboard(&it.compositor.socket, BAR_NAMESPACE);
    hold(&mut it, on_bar, true);
    key(&mut it, ESCAPE, true);
    drop(bar);
    it.compositor.settle();
    it.window.pump_checked();
    assert!(!it.window.toplevel_has_keyboard(), "the key is down");
    key(&mut it, ESCAPE, false);
    assert!(it.window.toplevel_has_keyboard(), "the bar has gone");
    hold(&mut it, on_bar, false);
    shell.release_name(SHELL_BUS_NAME).expect("the name");
}

/// The same while an input method has grabbed the keyboard for a text field: the bar hears of
/// Escape, and the input method of nothing, not of a key that it would take for one that is down.
/// It has the keys again after that.
// Mutation checks: leave the key to the grab; send it on to both.
fn when_an_input_method_has_the_keys(registry: &Registry) {
    let shell = icedtea_bus::Connection::session().expect("the bus");
    shell.request_name(SHELL_BUS_NAME).expect("the name");
    let mut it = Desktop::new(registry, Duration::from_secs(10));
    it.wait_for_shell(&shell);
    let mut method = InputMethodClient::spawn(&it.compositor.socket);
    let mut field = TextInputClient::spawn(&it.compositor.socket);
    assert!(field.wait_until(|it| it.entered() >= 1));
    let mut bar = LayerPanelClient::map_without_keyboard(&it.compositor.socket, BAR_NAMESPACE);
    let (width, height) = it.compositor.output_size();
    let mut entered = 1;
    for round in 0..2 {
        field.enable();
        assert!(method.wait_until(|it| it.activates() > round), "{round}");
        if round == 0 {
            method.grab_keyboard();
        }
        // It has the keys, once the compositor knows of the grab.
        let before = method.grab_key_events();
        let deadline = Instant::now() + Duration::from_secs(20);
        while method.grab_key_events() == before {
            assert!(Instant::now() < deadline, "{round}: the grab has no keys");
            it.type_keys(&[A]);
            method.pump();
        }
        it.compositor.settle();
        method.pump();
        field.pump();
        let (before, heard) = (method.grab_key_events(), field.client().key_events());

        let button = |it: &mut Desktop, is_pressed: bool| {
            let y = f64::from(height - 100);
            it.pointer
                .motion_absolute(100.0, y, width as u32, height as u32);
            it.pointer.button(LEFT, is_pressed);
            it.pointer.frame();
            it.pointer.pump();
            it.compositor.settle();
        };
        button(&mut it, true);
        it.keyboard.key_down(ESCAPE);
        it.keyboard.pump();
        it.compositor.settle();
        bar.pump();
        assert_eq!(bar.keys_pressed().len(), round as usize + 1, "{round}");
        assert_eq!(bar.keys_pressed().last(), Some(&ESCAPE), "{round}");
        it.keyboard.key_up(ESCAPE);
        it.keyboard.pump();
        it.compositor.settle();
        button(&mut it, false);
        method.pump();
        field.pump();
        assert_eq!(method.grab_key_events(), before, "{round}");
        assert_eq!(method.grab_held().0, [0; 0], "{round}");
        assert_eq!(field.client().key_events(), heard, "{round}");
        // The field has the focus again.
        entered += 1;
        assert!(field.wait_until(|it| it.entered() >= entered), "{round}");
        // As a toolkit does when it loses the focus: what comes next is another session.
        field.disable();
    }
    shell.release_name(SHELL_BUS_NAME).expect("the name");
}

/// A surface of another program that wants the keyboard for itself has it again when the menu goes,
/// unless the user went to a window since. No popup is closed for that, and the lock screen loses
/// no key to it.
// Mutation checks: never give it back; also if the user has left it; not if it asks anew; close the
// popup; forget it behind the lock, or give it the keyboard there.
fn when_another_program_wants_the_keyboard(registry: &Registry) {
    let shell = icedtea_bus::Connection::session().expect("the bus");
    shell.request_name(SHELL_BUS_NAME).expect("the name");
    let mut it = Desktop::new(registry, Duration::from_secs(10));
    it.wait_for_shell(&shell);
    let mut bar = TestClient::map_layer_panel(&it.compositor.socket, 40);
    let open = |it: &mut Desktop| {
        it.type_keys(&[SUPER]);
        let menu = it.map(LAUNCHER_NAMESPACE, false);
        it.answer(&shell, true);
        menu
    };
    let has_it = LayerPanelClient::panel_has_keyboard;
    let mut other = it.map("other", false);
    drop(open(&mut it));
    assert!(other.wait_until(has_it), "the menu went");

    // Only noted while a popup has the keyboard.
    let menu = open(&mut it);
    it.click((100, 10));
    bar.pump();
    let click = bar.last_pointer_serial().expect("a click");
    bar.open_popup(PopupSpec::new(50, 50).grab(click));
    assert!(bar.wait_until(LayerPanelClient::popup_has_keyboard));
    drop(menu);
    it.compositor.settle();
    bar.pump();
    assert!(!bar.popup_done() && bar.popup_has_keyboard(), "the popup");
    bar.destroy_popup();
    assert!(other.wait_until(has_it), "after the popup");

    // And behind the lock.
    let menu = open(&mut it);
    let mut locker = SessionLockClient::spawn(&it.compositor.socket);
    locker.lock();
    assert!(locker.wait_locked());
    drop(menu);
    it.compositor.settle();
    let before = locker.key_events();
    other.pump();
    let had = other.key_events();
    it.type_keys(&[A]);
    other.pump();
    assert!(locker.key_events() >= before + 2, "the lock screen");
    assert_eq!(other.key_events(), had, "behind the lock");
    locker.unlock();
    it.compositor
        .wait_event(|event| *event == Event::SessionLockChanged(false));
    assert!(other.wait_until(has_it), "after the lock");

    // The user goes to the window, and is there again after the menu.
    let window = it.compositor.snapshot().windows[0].geometry;
    it.click((window.x + 40, window.y + 60));
    assert!(it.window.wait_until(TestClient::toplevel_has_keyboard));
    let menu = open(&mut it);
    it.heard();
    it.type_keys(&[ESCAPE, B]);
    it.unmap(menu);
    it.type_keys(&[C]);
    assert_eq!(it.heard(), [B, C], "the user has left the other");

    // It asks for it anew, while the menu has it, and while that is nowhere.
    other.set_takes_keyboard(false);
    other.commit();
    let mut menu = open(&mut it);
    other.set_takes_keyboard(true);
    other.commit();
    it.compositor.settle();
    menu.pump();
    other.pump();
    assert!(menu.panel_has_keyboard() && !other.panel_has_keyboard());
    drop(menu);
    assert!(other.wait_until(has_it), "anew, behind the menu");
    other.set_takes_keyboard(false);
    other.commit();
    assert!(it.window.wait_until(TestClient::toplevel_has_keyboard));
    other.set_takes_keyboard(true);
    assert!(other.wait_until(has_it), "anew");
    it.unmap(other);

    shell.release_name(SHELL_BUS_NAME).expect("the name");
}

/// What was held is lost, and so is what is typed on: the window has not the end of a word. The
/// user may well see that and begin again.
fn when_the_menu_is_late(registry: &Registry) {
    const HOLD: Duration = Duration::from_millis(300);
    let shell = icedtea_bus::Connection::session().expect("the bus");
    shell.request_name(SHELL_BUS_NAME).expect("the name");
    let mut it = Desktop::new(registry, HOLD);
    let short = Duration::from_millis(50);
    it.wait_for_shell(&shell);
    it.heard();

    // What the compositor sees as a pause.
    const PAUSE: Duration = Duration::from_millis(500);
    // Returns for how long, and whether without a pause. There is a
    // pause on a machine that is slow enough. A key is seen after it is sent, and before it is
    // answered for, so there was none if no answer came that long after the key before was sent.
    let type_on = |it: &mut Desktop, until: &dyn Fn(&mut Desktop, Duration) -> bool| {
        let start = Instant::now();
        let (mut last, mut longest) = (start, Duration::ZERO);
        for key in [SUPER, A] {
            it.keyboard.key_press(key);
        }
        loop {
            let sent = Instant::now();
            it.keyboard.key_press(B);
            it.keyboard.pump();
            longest = longest.max(last.elapsed());
            last = sent;
            if until(it, start.elapsed()) {
                return (start.elapsed(), longest < PAUSE);
            }
            std::thread::sleep(short);
        }
    };
    let past_the_hold = |_: &mut Desktop, since: Duration| since > Duration::from_millis(900);
    let pause = || std::thread::sleep(Duration::from_millis(700));
    let is_heard = |it: &mut Desktop, since: Duration| {
        assert!(since < Duration::from_secs(60), "it is lost for ever");
        it.heard().last() == Some(&B)
    };

    let (after, is_steady) = type_on(&mut it, &is_heard);
    assert!(!is_steady || after >= Duration::from_secs(5), "{after:?}");
    let mut menu = it.map(LAUNCHER_NAMESPACE, false);
    it.answer(&shell, true);
    menu.pump();
    assert_eq!(menu.keys_pressed(), [0; 0], "it is late");
    it.unmap(menu);

    // What is there before and lets go of a key then is still told.
    it.heard();
    it.keyboard.key_down(C);
    it.keyboard.pump();
    it.compositor.settle();
    assert_eq!(it.heard(), [C]);
    let (_, is_steady) = type_on(&mut it, &past_the_hold);
    let heard = it.heard();
    assert!(!is_steady || heard == [SUPER], "the rest of it: {heard:?}");
    let before = it.window.key_events();
    it.keyboard.key_up(C);
    it.keyboard.pump();
    it.compositor.settle();
    it.window.pump_checked();
    assert_eq!(it.window.key_events(), before + 1, "it was let go");
    pause();
    it.heard();
    it.type_keys(&[A]);
    assert_eq!(it.heard(), [A], "after a pause");

    // It comes after all, and has what follows.
    type_on(&mut it, &past_the_hold);
    it.heard();
    let mut menu = it.map(LAUNCHER_NAMESPACE, false);
    it.answer(&shell, true);
    it.type_keys(&[C]);
    menu.pump();
    assert_eq!(menu.keys_pressed(), [C]);
    it.unmap(menu);

    // The shell closes the menu, but says so late: the beginning of the line is lost, and no
    // window has the rest of it and Enter, whichever has the keyboard then.
    for has_other in [false, true] {
        it.type_keys(&[SUPER]);
        let menu = it.map(LAUNCHER_NAMESPACE, false);
        it.answer(&shell, true);
        it.heard();
        let (menu, other) = (Cell::new(Some(menu)), Cell::new(None));
        let (after, is_steady) = type_on(&mut it, &|it, since| {
            if since > Duration::from_millis(900)
                && let Some(menu) = menu.take()
            {
                let mut new = has_other
                    .then(|| TestClient::map_decorated_toplevel(&it.compositor.socket, "b", "B"));
                it.answer(&shell, false);
                drop(menu);
                let window = new.as_mut().unwrap_or(&mut it.window);
                assert!(window.wait_until(TestClient::toplevel_has_keyboard));
                other.set(new);
            }
            since > Duration::from_millis(1800)
        });
        let mut other = other.take();
        let mut heard = |it: &mut Desktop| match &mut other {
            Some(other) => {
                other.pump_checked();
                [it.heard(), other.keys_pressed().to_vec()].concat()
            }
            None => it.heard(),
        };
        it.compositor.settle();
        let rest = heard(&mut it);
        let is_known = is_steady && after < Duration::from_secs(5);
        assert!(!is_known || rest.is_empty(), "{has_other}: {rest:?}");
        pause();
        it.type_keys(&[C]);
        assert_eq!(heard(&mut it).last(), Some(&C), "{has_other}: a pause");
        drop(other);
        assert!(it.window.wait_until(TestClient::toplevel_has_keyboard));
        it.heard();
    }

    // The menu had Escape and is there yet. What it gets then is a word as any other.
    it.type_keys(&[SUPER]);
    let mut menu = it.map(LAUNCHER_NAMESPACE, false);
    it.answer(&shell, true);
    it.type_keys(&[ESCAPE]);
    pause();
    it.heard();
    let start = Instant::now();
    it.keyboard.key_press(A);
    it.keyboard.pump();
    let _ = it.compositor.snapshot();
    menu.pump();
    assert_eq!(menu.keys_pressed().last(), Some(&A), "it stays");
    drop(menu);
    assert!(it.window.wait_until(TestClient::toplevel_has_keyboard));
    it.keyboard.key_press(B);
    it.keyboard.pump();
    let is_steady = start.elapsed() < PAUSE;
    it.compositor.settle();
    let heard = it.heard();
    assert!(!is_steady || heard.is_empty(), "it stayed: {heard:?}");
    pause();

    // The shortcut does what it does, and closes it. What follows is not the rest of the word.
    type_on(&mut it, &past_the_hold);
    it.heard();
    it.asked();
    let start = Instant::now();
    for key in [SUPER, C] {
        it.keyboard.key_press(key);
    }
    it.keyboard.pump();
    it.answer(&shell, false);
    let is_in_time = start.elapsed() < HOLD;
    let heard = it.heard();
    assert!(!is_in_time || heard == [SUPER, C], "{heard:?}");
    // The next to ask for the name gets it.
    shell.release_name(SHELL_BUS_NAME).expect("the name");
}
