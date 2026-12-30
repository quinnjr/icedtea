//! An input method that types on: it grabs the keyboard, and sends what it does not use
//! back with a virtual keyboard, as fcitx5 does.

use std::io::Write as _;
use std::os::fd::{AsFd as _, OwnedFd};
use std::os::unix::fs::FileExt as _;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_keyboard, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum, delegate_noop};
use wayland_protocols_misc::zwp_input_method_v2::client::{
    zwp_input_method_keyboard_grab_v2, zwp_input_method_manager_v2, zwp_input_method_v2,
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1, zwp_virtual_keyboard_v1,
};

#[derive(Default)]
struct Seen {
    stop: AtomicBool,
    grabs: AtomicU32,
    keys: AtomicU32,
    lost: AtomicU32,
}

/// Runs on a thread of its own until it is dropped.
pub struct TypingInputMethod {
    seen: Arc<Seen>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl TypingInputMethod {
    /// Connect, and be the seat's input method by the time that this returns.
    pub fn spawn(socket: &str) -> Self {
        let stream = UnixStream::connect(crate::runtime_dir().join(socket)).expect("connect");
        let connection = Connection::from_socket(stream).expect("connection");
        let (globals, mut queue) = registry_queue_init::<Engine>(&connection).expect("globals");
        let qh = queue.handle();
        let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=5, ()).expect("wl_seat");
        let methods: zwp_input_method_manager_v2::ZwpInputMethodManagerV2 =
            globals.bind(&qh, 1..=1, ()).expect("input methods");
        let keyboards = globals.bind(&qh, 1..=1, ()).expect("virtual keyboards");
        let seen: Arc<Seen> = Arc::default();
        let mut engine = Engine {
            method: methods.get_input_method(&seat, &qh, ()),
            seat,
            keyboards,
            grab: None,
            keyboard: None,
            keymap: Vec::new(),
            is_ready: false,
            activated: false,
            deactivated: false,
            down: Vec::new(),
            seen: seen.clone(),
        };
        queue.roundtrip(&mut engine).expect("roundtrip");
        let thread = std::thread::spawn(move || {
            while !engine.seen.stop.load(Ordering::SeqCst) {
                // The compositor may be gone first.
                if queue.roundtrip(&mut engine).is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        Self {
            seen,
            thread: Some(thread),
        }
    }

    /// How often it was told a keymap by a grab.
    pub fn grabs(&self) -> u32 {
        self.seen.grabs.load(Ordering::SeqCst)
    }

    /// How many presses it was told of.
    pub fn keys(&self) -> u32 {
        self.seen.keys.load(Ordering::SeqCst)
    }

    /// How many keys it could do nothing with, as it had no keymap.
    pub fn lost(&self) -> u32 {
        self.seen.lost.load(Ordering::SeqCst)
    }
}

impl Drop for TypingInputMethod {
    fn drop(&mut self) {
        self.seen.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Engine {
    seat: wl_seat::WlSeat,
    method: zwp_input_method_v2::ZwpInputMethodV2,
    keyboards: zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    grab: Option<zwp_input_method_keyboard_grab_v2::ZwpInputMethodKeyboardGrabV2>,
    keyboard: Option<zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1>,
    keymap: Vec<u8>,
    is_ready: bool,
    activated: bool,
    deactivated: bool,
    down: Vec<u32>,
    seen: Arc<Seen>,
}

impl Engine {
    fn send(&mut self, key: u32, state: u32) {
        let Some(keyboard) = self.keyboard.as_ref().filter(|_| self.is_ready) else {
            self.seen.lost.fetch_add(1, Ordering::SeqCst);
            return;
        };
        keyboard.key(0, key, state);
        self.down.retain(|down| *down != key);
        if state == 1 {
            self.down.push(key);
        }
    }

    fn take_keymap(&mut self, fd: OwnedFd, size: u32) {
        let mut keymap = vec![0; size as usize];
        let file = std::fs::File::from(fd);
        file.read_exact_at(&mut keymap, 0).expect("a keymap");
        self.seen.grabs.fetch_add(1, Ordering::SeqCst);
        if keymap == self.keymap && self.is_ready {
            return;
        }
        self.keymap = keymap;
        let Some(keyboard) = &self.keyboard else {
            return;
        };
        let flags = rustix::fs::MemfdFlags::CLOEXEC;
        let fd = rustix::fs::memfd_create("typing-input-method", flags).expect("memfd");
        let mut file = std::fs::File::from(fd);
        file.write_all(&self.keymap).expect("write");
        keyboard.keymap(1, file.as_fd(), size);
        self.is_ready = true;
    }

    fn all_told(&mut self, qh: &QueueHandle<Self>) {
        if std::mem::take(&mut self.deactivated) {
            if let Some(grab) = self.grab.take() {
                grab.release();
            }
            for key in std::mem::take(&mut self.down) {
                self.send(key, 0);
            }
            if let Some(keyboard) = self.keyboard.take() {
                keyboard.destroy();
            }
        }
        if std::mem::take(&mut self.activated) {
            if let Some(keyboard) = self.keyboard.take() {
                keyboard.destroy();
            }
            self.keyboard = Some(self.keyboards.create_virtual_keyboard(&self.seat, qh, ()));
            self.is_ready = false;
            if let Some(grab) = self.grab.take() {
                grab.release();
            }
            self.grab = Some(self.method.grab_keyboard(qh, ()));
        }
    }
}

impl Dispatch<zwp_input_method_v2::ZwpInputMethodV2, ()> for Engine {
    fn event(
        engine: &mut Self,
        _: &zwp_input_method_v2::ZwpInputMethodV2,
        event: zwp_input_method_v2::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            zwp_input_method_v2::Event::Activate => engine.activated = true,
            zwp_input_method_v2::Event::Deactivate => engine.deactivated = true,
            zwp_input_method_v2::Event::Done => engine.all_told(qh),
            zwp_input_method_v2::Event::Unavailable => panic!("there is another input method"),
            _ => {}
        }
    }
}

impl Dispatch<zwp_input_method_keyboard_grab_v2::ZwpInputMethodKeyboardGrabV2, ()> for Engine {
    fn event(
        engine: &mut Self,
        _: &zwp_input_method_keyboard_grab_v2::ZwpInputMethodKeyboardGrabV2,
        event: zwp_input_method_keyboard_grab_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_input_method_keyboard_grab_v2::Event::Keymap { format, fd, size } => {
                // It does nothing about there being none.
                if format == WEnum::Value(wl_keyboard::KeymapFormat::XkbV1) {
                    engine.take_keymap(fd, size);
                }
            }
            zwp_input_method_keyboard_grab_v2::Event::Key { key, state, .. } => {
                let is_press = state == WEnum::Value(wl_keyboard::KeyState::Pressed);
                engine
                    .seen
                    .keys
                    .fetch_add(is_press.into(), Ordering::SeqCst);
                engine.send(key, is_press.into());
            }
            zwp_input_method_keyboard_grab_v2::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                if let Some(keyboard) = engine.keyboard.as_ref().filter(|_| engine.is_ready) {
                    keyboard.modifiers(mods_depressed, mods_latched, mods_locked, group);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Engine {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(Engine: ignore wl_seat::WlSeat);
delegate_noop!(Engine: zwp_input_method_manager_v2::ZwpInputMethodManagerV2);
delegate_noop!(Engine: zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1);
delegate_noop!(Engine: zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1);
