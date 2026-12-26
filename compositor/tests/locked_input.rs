//! What programs can do to a locked session, and see of it. The table is in
//! "What programs can do while it is locked" in
//! `docs/superpowers/specs/2026-09-19-de-session-vm-design.md`.
//!
//! Each test that is ignored shows a gap that is there today, and that only `wlr` can
//! close: it tells its caller neither whose a key or a click is, nor of who asks for a
//! picture or for a global. They are to run once it does.

#[path = "support/binary.rs"]
mod binary;

use icedtea_compositor::dbus::DbCommand;
use icedtea_compositor::lock::ContextSocket;
use icedtea_harness::{
    Compositor, DataControlClient, IdleInhibitClient, IdleNotifyClient, InputMethodClient,
    ScreencopyClient, SessionLockClient, TestClient, VirtualKeyboardClient, VirtualPointerClient,
    advertised_globals, runtime_dir,
};

const BTN_LEFT: u32 = 0x110;
const KEY_LEFTCTRL: u32 = 29;
const KEY_A: u32 = 30;
const KEY_LEFTALT: u32 = 56;
const KEY_CAPSLOCK: u32 = 58;
const KEY_DELETE: u32 = 111;
const TEXT: &str = "text/plain;charset=utf-8";

/// A socket like the one that Flatpak gives to an app.
fn sandbox(comp: &Compositor) -> ContextSocket {
    let common = runtime_dir().join(&comp.socket);
    let path = runtime_dir().join(format!("{}-sandbox", comp.socket));
    ContextSocket::open(&common, path, "org.flatpak", "1").expect("a sandbox")
}

fn path_of(sandbox: &ContextSocket) -> &str {
    sandbox.path().to_str().expect("text")
}

fn locked(comp: &Compositor) -> SessionLockClient {
    let mut locker = SessionLockClient::spawn(&comp.socket);
    locker.lock();
    assert!(locker.wait_locked(), "never locked");
    comp.settle();
    locker
}

/// A keyboard and a pointer that programs bring along.
struct Virtual {
    keyboard: VirtualKeyboardClient,
    pointer: VirtualPointerClient,
}

impl Virtual {
    fn new(socket: &str) -> Self {
        Self {
            keyboard: VirtualKeyboardClient::spawn(socket),
            pointer: VirtualPointerClient::spawn(socket),
        }
    }

    fn type_and_click(&mut self) {
        self.keyboard.key_press(KEY_A);
        self.keyboard.pump();
        self.pointer.motion_absolute(50.0, 50.0, 100, 100);
        self.pointer.button(BTN_LEFT, true);
        self.pointer.button(BTN_LEFT, false);
        self.pointer.frame();
        self.pointer.pump();
    }
}

/// It could try one password after the other, or have the account locked by wrong ones.
/// The locker reads the keys of the user's own by the keymap and the modifiers of a new
/// keyboard as well, from when that is made.
fn assert_nothing_is_typed(comp: &Compositor, socket: &str) {
    let mut from_before = Virtual::new(socket);
    // They stand in for the user's: a headless backend has none. A seat without does not
    // let the locker have any.
    let mut users = Virtual::new(&comp.socket);
    let mut locker = locked(comp);
    let mut seen = |comp: &Compositor| {
        comp.settle();
        let buttons = locker.pointer_buttons();
        (locker.key_events(), buttons, locker.keymaps_and_modifiers())
    };
    users.type_and_click();
    let before = seen(comp);
    assert_eq!((before.0, before.1), (2, 2), "the control");

    from_before.type_and_click();
    from_before.keyboard.key_press(KEY_CAPSLOCK);
    from_before.keyboard.pump();
    assert_eq!(seen(comp), before, "(keys, buttons, (keymaps, modifiers))");
    let mut new = Virtual::new(socket);
    assert_eq!(seen(comp), before, "by being there");
    new.type_and_click();
    assert_eq!(seen(comp), before, "a new one");
}

#[test]
#[ignore = "needs wlr to tell whose a key or a click is"]
fn a_sandboxed_app_types_nothing_at_the_lock_screen() {
    let comp = Compositor::spawn();
    let sandbox = sandbox(&comp);
    assert_nothing_is_typed(&comp, path_of(&sandbox));
}

#[test]
#[ignore = "needs wlr to tell whose a key or a click is"]
fn a_program_types_nothing_at_the_lock_screen() {
    let comp = Compositor::spawn();
    assert_nothing_is_typed(&comp, &comp.socket);
}

/// An input method gets no keys while it is locked, but may still write.
#[test]
#[ignore = "needs wlr to keep input methods from a lock surface"]
fn an_input_method_writes_nothing_at_the_lock_screen() {
    let comp = Compositor::spawn();
    let _users = Virtual::new(&comp.socket);
    let mut method = InputMethodClient::spawn(&comp.socket);
    let mut locker = locked(&comp);
    locker.take_text();
    comp.settle();
    method.pump();
    method.send_commit(None, Some("a guess"), None);
    comp.settle();
    assert_eq!(locker.texts(), [""; 0]);
    assert_eq!(method.activates(), 0, "it was told of the field");
}

/// The way out is for whoever is there: it ends every app.
#[test]
#[ignore = "needs wlr to tell whose a key or a click is"]
fn a_program_does_not_bring_up_the_way_out() {
    let comp = Compositor::spawn();
    let sandbox = sandbox(&comp);
    let _locker = locked(&comp);
    let before = ScreencopyClient::spawn(&comp.socket).capture();
    let mut keyboard = VirtualKeyboardClient::spawn(path_of(&sandbox));
    keyboard.key_down(KEY_LEFTCTRL);
    keyboard.key_down(KEY_LEFTALT);
    keyboard.key_press(KEY_DELETE);
    keyboard.key_up(KEY_LEFTALT);
    keyboard.key_up(KEY_LEFTCTRL);
    keyboard.pump();
    comp.settle();
    let after = ScreencopyClient::spawn(&comp.socket).capture();
    assert!(after.bytes == before.bytes, "the notice is there");
}

/// The screen would stay on, or come on, with nobody there.
#[test]
#[ignore = "needs wlr to tell whose a key or a click is"]
fn a_program_is_not_the_user_coming_back() {
    let comp = Compositor::spawn();
    let sandbox = sandbox(&comp);
    let _locker = locked(&comp);
    for socket in [path_of(&sandbox), &comp.socket] {
        let mut idle = IdleNotifyClient::spawn(&comp.socket);
        idle.notification(50);
        assert!(idle.wait_idled(), "the control: nobody is there");
        Virtual::new(socket).type_and_click();
        comp.settle();
        // It would be idle again after that, if it had been otherwise.
        assert!(!idle.resumed_within(300), "a program woke it up");
    }
}

/// A film that goes on behind the lock screen would keep the screen on for good.
#[test]
#[ignore = "needs wlr to leave out idle inhibitors while locked"]
fn a_window_does_not_keep_a_locked_screen_on() {
    let comp = Compositor::spawn();
    let mut film = IdleInhibitClient::spawn(&comp.socket);
    film.create_inhibitor();
    let _locker = locked(&comp);
    let mut idle = IdleNotifyClient::spawn(&comp.socket);
    idle.notification(50);
    assert!(idle.wait_idled(), "it keeps it on");
}

/// A picture of the lock screen shows the user's name, and how much of the password is
/// typed when.
#[test]
#[ignore = "needs wlr to ask who may have a picture, or see a global"]
fn a_sandboxed_app_has_no_picture_of_the_lock_screen() {
    let comp = Compositor::spawn();
    let sandbox = sandbox(&comp);
    let _locker = locked(&comp);
    let globals = advertised_globals(path_of(&sandbox));
    let sees = |name: &str| globals.iter().any(|global| global == name);
    if sees("zwlr_screencopy_manager_v1") {
        let mut camera = ScreencopyClient::spawn(path_of(&sandbox));
        assert!(camera.capture_all().is_empty(), "it has a picture");
    }
}

/// A sandbox is there to keep an app from what these give, locked or not.
#[test]
#[ignore = "needs wlr to ask who may have a picture, or see a global"]
fn a_sandboxed_app_is_offered_nothing_that_is_for_the_desktop() {
    const FOR_THE_DESKTOP: [&str; 10] = [
        "ext_session_lock_manager_v1",
        "zwlr_data_control_manager_v1",
        "zwlr_gamma_control_manager_v1",
        "zwlr_layer_shell_v1",
        "zwlr_output_manager_v1",
        "zwlr_output_power_manager_v1",
        "zwlr_screencopy_manager_v1",
        "zwlr_virtual_pointer_manager_v1",
        "zwp_input_method_manager_v2",
        "zwp_virtual_keyboard_manager_v1",
    ];
    let comp = Compositor::spawn();
    let sandbox = sandbox(&comp);
    let to_all = advertised_globals(&comp.socket);
    let to_the_app = advertised_globals(path_of(&sandbox));
    for name in FOR_THE_DESKTOP {
        assert!(to_all.iter().any(|it| it == name), "the control: {name}");
    }
    let offered: Vec<_> = to_the_app
        .iter()
        .filter(|name| FOR_THE_DESKTOP.contains(&name.as_str()))
        .collect();
    assert!(offered.is_empty(), "{offered:?}");
}

/// The clipboard has passwords in it. Clipboard managers go on, as they had it before.
#[test]
#[ignore = "needs wlr to ask who may have a picture, or see a global"]
fn a_sandboxed_app_does_not_have_the_clipboard_of_a_locked_session() {
    let comp = Compositor::spawn();
    let sandbox = sandbox(&comp);
    let mut owner = DataControlClient::spawn(&comp.socket);
    owner.set_clipboard(TEXT, b"secret");
    let _locker = locked(&comp);
    let globals = advertised_globals(path_of(&sandbox));
    if globals
        .iter()
        .any(|it| it == "zwlr_data_control_manager_v1")
    {
        let mut app = DataControlClient::spawn(path_of(&sandbox));
        assert!(app.wait_until(DataControlClient::has_offer));
        assert_ne!(app.read_selection(&mut owner, TEXT), b"secret");
    }
}

/// Whoever takes a picture, a remote desktop too, has the lock screen and none of what is
/// below it.
#[test]
fn a_picture_of_a_locked_session_has_no_desktop_in_it() {
    let comp = Compositor::spawn();
    let mut empty = ScreencopyClient::spawn(&comp.socket);
    let locker = locked(&comp);
    let expected = empty.capture();
    drop(locker);
    drop(comp);

    let comp = Compositor::spawn();
    let app = TestClient::map_toplevel(&comp.socket, "app", "app");
    let mut camera = ScreencopyClient::spawn(&comp.socket);
    let unlocked = camera.capture();
    assert!(unlocked.bytes != expected.bytes, "the control");
    let _locker = locked(&comp);
    assert!(camera.capture().bytes == expected.bytes);
    app.detach();
}

/// Programs can have the desktop do things while it is locked, as they could end each
/// other. But nothing takes the keys from the lock screen, and nothing unlocks.
#[test]
fn no_call_takes_the_keys_from_the_lock_screen() {
    let comp = Compositor::spawn();
    let mut keyboard = VirtualKeyboardClient::spawn(&comp.socket);
    let mut app = TestClient::map_toplevel(&comp.socket, "app", "app");
    assert!(app.wait_until(TestClient::has_input_serial));
    keyboard.key_press(KEY_A);
    assert!(app.wait_until(|app| app.key_events() == 2), "the control");
    let id = comp.snapshot().windows[0].id;
    let mut locker = locked(&comp);
    let picture = ScreencopyClient::spawn(&comp.socket).capture();

    let calls = [
        DbCommand::Focus(id),
        DbCommand::Fullscreen(id, true),
        DbCommand::Minimize(id, true),
        DbCommand::Minimize(id, false),
        DbCommand::SetWorkspace(2),
        DbCommand::MoveToWorkspace(id, 2),
        DbCommand::Focus(id),
        DbCommand::ReloadConfig,
    ];
    for call in calls {
        let what = format!("{call:?}");
        let before = locker.key_events();
        comp.send(call);
        comp.settle();
        assert!(comp.session_locked(), "{what}");
        keyboard.key_press(KEY_A);
        keyboard.pump();
        assert_eq!(locker.key_events(), before + 2, "{what}");
        app.pump();
        assert_eq!(app.key_events(), 2, "{what}");
        let now = ScreencopyClient::spawn(&comp.socket).capture();
        assert!(now.bytes == picture.bytes, "{what} shows");
    }
}

/// All that a program is offered. Whatever is added here can be done and seen while the
/// session is locked as well, so it needs a row in the table: `ext_image_copy_capture`,
/// `zwlr_export_dmabuf`, both kinds of `foreign_toplevel` and `ext_transient_seat` are not
/// there for a reason.
#[test]
fn nothing_else_is_offered() {
    const KNOWN: [&str; 37] = [
        "ext_idle_notifier_v1",
        "ext_session_lock_manager_v1",
        "wl_compositor",
        "wl_data_device_manager",
        "wl_output",
        "wl_seat",
        "wl_shm",
        "wl_subcompositor",
        "wp_content_type_manager_v1",
        "wp_cursor_shape_manager_v1",
        "wp_fractional_scale_manager_v1",
        "wp_presentation",
        "wp_security_context_manager_v1",
        "wp_single_pixel_buffer_manager_v1",
        "wp_tearing_control_manager_v1",
        "wp_viewporter",
        "xdg_activation_v1",
        "xdg_wm_base",
        "xwayland_shell_v1",
        "zwlr_data_control_manager_v1",
        "zwlr_gamma_control_manager_v1",
        "zwlr_layer_shell_v1",
        "zwlr_output_manager_v1",
        "zwlr_output_power_manager_v1",
        "zwlr_screencopy_manager_v1",
        "zwlr_virtual_pointer_manager_v1",
        "zwp_idle_inhibit_manager_v1",
        "zwp_input_method_manager_v2",
        "zwp_keyboard_shortcuts_inhibit_manager_v1",
        "zwp_pointer_constraints_v1",
        "zwp_primary_selection_device_manager_v1",
        "zwp_relative_pointer_manager_v1",
        "zwp_tablet_manager_v2",
        "zwp_text_input_manager_v3",
        "zwp_virtual_keyboard_manager_v1",
        "zxdg_decoration_manager_v1",
        "zxdg_output_manager_v1",
    ];
    let Some((compositor, _bus, address)) = binary::compositor(runtime_dir(), "headless") else {
        return;
    };
    let conn = icedtea_bus::connect(zbus::connection::Builder::address(address.as_str()))
        .expect("connect to the bus");
    let socket: String = binary::wait_for("the compositor to serve", || {
        conn.call_method(
            Some(icedtea_contract::COMPOSITOR_BUS_NAME),
            icedtea_contract::COMPOSITOR_PATH,
            Some(icedtea_contract::COMPOSITOR_IFACE),
            "WaylandDisplay",
            &(),
        )
        .ok()?
        .body()
        .deserialize()
        .ok()
    });
    let mut offered = advertised_globals(&socket);
    offered.sort();
    offered.dedup();
    assert_eq!(offered, KNOWN);
    drop(compositor);
}
