//! The lock itself: the Wayland connection, a surface for each output, and the loop.

use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::FileExt as _;
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, poll};
use rustix::fs::MemfdFlags;
use rustix::time::{
    Itimerspec, TimerfdClockId, TimerfdFlags, TimerfdTimerFlags, Timespec, timerfd_settime,
};
use wayland_client::backend::WaylandError;
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_registry,
    wl_seat, wl_shm, wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::ext::session_lock::v1::client::{
    ext_session_lock_manager_v1, ext_session_lock_surface_v1, ext_session_lock_v1,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};

use crate::Setup;
use crate::attempt::Attempts;
use crate::flow::{Flow, Key, Outcome};
use crate::keys::Keys;
use crate::paint::{self, View};
use crate::starts::Starts;
use crate::sys::{self, Now};

/// How many seconds a turn of the loop may take. One that hangs, as on a file of a mount that does
/// not answer, ends the program, and the daemon starts another.
const TURN: u32 = 10;
/// The longest keymap that is read.
const LONGEST_KEYMAP: u32 = 4 << 20;

/// Lock the session, and return once the user has unlocked it. An error leaves it locked.
pub fn lock(setup: &Setup, starts: &Starts) -> io::Result<()> {
    sys::alarm(TURN);
    let connection = Connection::connect_to_env().map_err(io::Error::other)?;
    let mut queue = connection.new_event_queue();
    let handle = queue.handle();
    connection.display().get_registry(&handle, ());
    let mut screen = Screen::new(setup, starts.is_plain(), handle)?;
    queue.roundtrip(&mut screen).map_err(io::Error::other)?;
    screen.take_lock()?;
    let timer = rustix::time::timerfd_create(
        TimerfdClockId::Boottime,
        TimerfdFlags::CLOEXEC | TimerfdFlags::NONBLOCK,
    )?;
    if starts.is_plain() {
        say!("the last ones have ended without an unlock: this is the plain version");
    }
    loop {
        sys::alarm(TURN);
        queue
            .dispatch_pending(&mut screen)
            .map_err(io::Error::other)?;
        match screen.turn() {
            Outcome::Locked => {}
            Outcome::Unlock => {
                unlock(&mut screen, &mut queue)?;
                starts.forget();
                return Ok(());
            }
            Outcome::GiveUp => {
                return Err(io::Error::other("--ask cannot be started any more"));
            }
        }
        if screen.is_finished {
            return Err(io::Error::other("someone else has the lock"));
        }
        wait(&screen, &connection, &queue, &timer)?;
    }
}

/// Unlock, and wait until the compositor has heard of it: it would take the end of a connection for
/// that of a locker.
fn unlock(screen: &mut Screen, queue: &mut EventQueue<Screen>) -> io::Result<()> {
    if let Some(lock) = screen.lock.take() {
        lock.unlock_and_destroy();
    }
    queue.roundtrip(screen).map_err(io::Error::other)?;
    Ok(())
}

/// Wait for the compositor, for `--ask`, or until something is due.
fn wait(
    screen: &Screen,
    connection: &Connection,
    queue: &EventQueue<Screen>,
    timer: &OwnedFd,
) -> io::Result<()> {
    let is_full = match connection.flush() {
        Ok(()) => false,
        Err(WaylandError::Io(err)) if err.kind() == io::ErrorKind::WouldBlock => true,
        Err(err) => return Err(io::Error::other(err)),
    };
    let Some(guard) = queue.prepare_read() else {
        return Ok(());
    };
    // A time of zero would be none.
    let due = screen.due().map(|due| due.max(Duration::from_nanos(1)));
    let due = Timespec::try_from(due.unwrap_or_default()).map_err(io::Error::other)?;
    let none = Timespec::default();
    let once = Itimerspec {
        it_interval: none,
        it_value: due,
    };
    timerfd_settime(timer, TimerfdTimerFlags::ABSTIME, &once)?;
    let compositor = guard.connection_fd();
    let mut wanted = PollFlags::IN;
    wanted.set(PollFlags::OUT, is_full);
    let mut any = vec![
        PollFd::new(&compositor, wanted),
        PollFd::new(timer, PollFlags::IN),
    ];
    let asked = screen.asker.socket();
    if let Some(asked) = &asked {
        any.push(PollFd::new(asked, PollFlags::IN));
    }
    sys::alarm(0);
    let polled = poll(&mut any, None);
    sys::alarm(TURN);
    match polled {
        Err(rustix::io::Errno::INTR) => return Ok(()),
        polled => polled?,
    };
    let is_there = any[0].revents().difference(PollFlags::OUT) != PollFlags::empty();
    drop(any);
    if is_there {
        match guard.read() {
            Ok(_) => {}
            Err(WaylandError::Io(err)) if err.kind() == io::ErrorKind::WouldBlock => {}
            Err(err) => return Err(io::Error::other(err)),
        }
    }
    Ok(())
}

struct Output {
    /// Its number in the registry.
    name: u32,
    output: wl_output::WlOutput,
    shown: Option<Shown>,
}

/// What there is on an output.
struct Shown {
    surface: wl_surface::WlSurface,
    lock_surface: ext_session_lock_surface_v1::ExtSessionLockSurfaceV1,
    viewport: Option<wp_viewport::WpViewport>,
    field: wl_surface::WlSurface,
    place: wl_subsurface::WlSubsurface,
    is_configured: bool,
    /// The compositor will say when it wants another frame.
    is_waiting: bool,
    painted: Option<View>,
}

struct Screen {
    handle: QueueHandle<Screen>,
    flow: Flow,
    asker: Attempts,
    keys: Keys,
    times_cleared: u32,

    compositor: Option<wl_compositor::WlCompositor>,
    subcompositor: Option<wl_subcompositor::WlSubcompositor>,
    shm: Option<wl_shm::WlShm>,
    viewporter: Option<wp_viewporter::WpViewporter>,
    manager: Option<ext_session_lock_manager_v1::ExtSessionLockManagerV1>,
    seat: Option<wl_seat::WlSeat>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    outputs: Vec<Output>,

    lock: Option<ext_session_lock_v1::ExtSessionLockV1>,
    is_plain: bool,
    is_locked: bool,
    is_finished: bool,
}

impl Screen {
    fn new(setup: &Setup, is_plain: bool, handle: QueueHandle<Screen>) -> io::Result<Self> {
        Ok(Self {
            handle,
            flow: Flow::new(Now::read())?,
            asker: Attempts::new(setup),
            keys: Keys::new(),
            times_cleared: 0,
            compositor: None,
            subcompositor: None,
            shm: None,
            viewporter: None,
            manager: None,
            seat: None,
            keyboard: None,
            pointer: None,
            outputs: Vec::new(),
            lock: None,
            is_plain,
            is_locked: false,
            is_finished: false,
        })
    }

    /// Ask for the lock, and cover each output.
    fn take_lock(&mut self) -> io::Result<()> {
        let missing = |what| io::Error::other(format!("the compositor has no {what}"));
        if self.compositor.is_none() || self.subcompositor.is_none() || self.shm.is_none() {
            return Err(missing("surfaces"));
        }
        let manager = self.manager.as_ref();
        let manager = manager.ok_or_else(|| missing("lock for this program"))?;
        self.lock = Some(manager.lock(&self.handle, ()));
        for index in 0..self.outputs.len() {
            self.cover(index);
        }
        Ok(())
    }

    /// Now a key counts, the next one that was read along with this as well.
    fn locked(&mut self) {
        self.is_locked = true;
        if self.is_plain {
            // It may be the user's own table that the last ones have died of.
            // SAFETY: there is one thread.
            unsafe {
                sys::keep_variables(|name| !["HOME", "XCOMPOSEFILE"].contains(&name));
            }
        }
        self.keys.load_compose();
        self.flow.locked();
    }

    fn cover(&mut self, index: usize) {
        let (Some(lock), Some(compositor), Some(subcompositor)) =
            (&self.lock, &self.compositor, &self.subcompositor)
        else {
            return;
        };
        let output = &mut self.outputs[index];
        let name = output.name;
        let surface = compositor.create_surface(&self.handle, ());
        let lock_surface = lock.get_lock_surface(&surface, &output.output, &self.handle, name);
        let viewporter = self.viewporter.as_ref();
        let viewport = viewporter.map(|it| it.get_viewport(&surface, &self.handle, ()));
        let field = compositor.create_surface(&self.handle, ());
        let place = subcompositor.get_subsurface(&field, &surface, &self.handle, ());
        place.set_desync();
        output.shown = Some(Shown {
            surface,
            lock_surface,
            viewport,
            field,
            place,
            is_configured: false,
            is_waiting: false,
            painted: None,
        });
    }

    /// The output has this size now.
    fn configure(&mut self, name: u32, serial: u32, width: i32, height: i32) {
        let Some(shm) = self.shm.clone() else {
            return;
        };
        let output = self.outputs.iter_mut().find(|output| output.name == name);
        let Some(shown) = output.and_then(|output| output.shown.as_mut()) else {
            return;
        };
        shown.lock_surface.ack_configure(serial);
        // One pixel is enough where it can be stretched. It is the one in the middle of nine, as
        // some renderers mix what is at the edge of a buffer with what is not there.
        let (across, down) = match &shown.viewport {
            Some(viewport) => {
                viewport.set_source(1.0, 1.0, 1.0, 1.0);
                viewport.set_destination(width, height);
                (3, 3)
            }
            None => (width, height),
        };
        let count = usize::try_from(across * down).unwrap_or(0);
        let pixels = (0xff00_0000 | paint::BACKGROUND)
            .to_le_bytes()
            .repeat(count);
        match buffer(&shm, &self.handle, &pixels, across, down) {
            Ok(buffer) => shown.surface.attach(Some(&buffer), 0, 0),
            Err(err) => {
                say!("cannot paint: {err}");
                return;
            }
        }
        shown.surface.damage_buffer(0, 0, across, down);
        let (left, top) = ((width - paint::WIDTH) / 2, (height - paint::HEIGHT) / 2);
        shown.place.set_position(left, top);
        shown.surface.commit();
        shown.is_configured = true;
    }

    /// When [`Self::turn`] has something to do.
    fn due(&self) -> Option<Duration> {
        self.flow.due().into_iter().chain(self.keys.due()).min()
    }

    /// Do what is due, hear what `--ask` has said, and paint what has changed.
    fn turn(&mut self) -> Outcome {
        let now = Now::read();
        self.flow.tick(now, &mut self.asker);
        while let Some(said) = self.asker.hear() {
            let outcome = self.flow.said(said.ok(), Now::read(), &mut self.asker);
            if outcome != Outcome::Locked {
                return outcome;
            }
        }
        if let Some(key) = self.keys.repeat(now.boot) {
            self.key(key, now);
        }
        self.forget_dead_keys();
        self.paint();
        Outcome::Locked
    }

    fn key(&mut self, key: Key, now: Now) {
        self.flow.key(key, now, &mut self.asker);
        self.forget_dead_keys();
    }

    fn forget_dead_keys(&mut self) {
        if self.times_cleared != self.flow.times_cleared() {
            self.times_cleared = self.flow.times_cleared();
            self.keys.reset();
        }
    }

    fn paint(&mut self) {
        let Some(shm) = &self.shm else {
            return;
        };
        let view = View::of(&self.flow, self.keys.is_caps_lock_on());
        let mut pixels = None;
        for output in &mut self.outputs {
            let Some(shown) = &mut output.shown else {
                continue;
            };
            if !shown.is_configured || shown.is_waiting || shown.painted == Some(view) {
                continue;
            }
            let pixels = pixels.get_or_insert_with(|| view.paint());
            let (width, height) = (paint::WIDTH, paint::HEIGHT);
            match buffer(shm, &self.handle, pixels, width, height) {
                Ok(buffer) => shown.field.attach(Some(&buffer), 0, 0),
                Err(err) => {
                    say!("cannot paint: {err}");
                    continue;
                }
            }
            shown.field.damage_buffer(0, 0, width, height);
            shown.field.frame(&self.handle, output.name);
            shown.field.commit();
            shown.is_waiting = true;
            shown.painted = Some(view);
        }
    }

    fn remove_output(&mut self, name: u32) {
        let Some(index) = self.outputs.iter().position(|output| output.name == name) else {
            return;
        };
        let output = self.outputs.remove(index);
        if let Some(shown) = output.shown {
            shown.place.destroy();
            shown.field.destroy();
            if let Some(viewport) = shown.viewport {
                viewport.destroy();
            }
            shown.lock_surface.destroy();
            shown.surface.destroy();
        }
        output.output.release();
    }
}

/// A buffer of these pixels, which goes once the compositor has read it.
fn buffer(
    shm: &wl_shm::WlShm,
    handle: &QueueHandle<Screen>,
    pixels: &[u8],
    width: i32,
    height: i32,
) -> io::Result<wl_buffer::WlBuffer> {
    let memory = rustix::fs::memfd_create("icedtea-locker", MemfdFlags::CLOEXEC)?;
    let memory = std::fs::File::from(memory);
    memory.write_all_at(pixels, 0)?;
    let size = i32::try_from(pixels.len()).map_err(io::Error::other)?;
    let pool = shm.create_pool(memory.as_fd(), size, handle, ());
    let format = wl_shm::Format::Argb8888;
    let buffer = pool.create_buffer(0, width, height, width * 4, format, handle, ());
    pool.destroy();
    Ok(buffer)
}

impl Dispatch<wl_registry::WlRegistry, ()> for Screen {
    fn event(
        screen: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        (): &(),
        _: &Connection,
        handle: &QueueHandle<Self>,
    ) {
        let (name, interface, version) = match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => (name, interface, version),
            wl_registry::Event::GlobalRemove { name } => {
                screen.remove_output(name);
                return;
            }
            _ => return,
        };
        match interface.as_str() {
            "wl_compositor" => {
                screen.compositor = Some(registry.bind(name, version.min(4), handle, ()));
            }
            "wl_subcompositor" => {
                screen.subcompositor = Some(registry.bind(name, 1, handle, ()));
            }
            "wl_shm" => screen.shm = Some(registry.bind(name, 1, handle, ())),
            "wp_viewporter" => screen.viewporter = Some(registry.bind(name, 1, handle, ())),
            "ext_session_lock_manager_v1" => {
                screen.manager = Some(registry.bind(name, 1, handle, ()));
            }
            "wl_seat" if screen.seat.is_none() => {
                screen.seat = Some(registry.bind(name, version.min(7), handle, ()));
            }
            // Before that it cannot be given back.
            "wl_output" if version >= 3 => {
                screen.outputs.push(Output {
                    name,
                    output: registry.bind(name, 3, handle, ()),
                    shown: None,
                });
                screen.cover(screen.outputs.len() - 1);
            }
            _ => {}
        }
    }
}

impl Dispatch<ext_session_lock_v1::ExtSessionLockV1, ()> for Screen {
    fn event(
        screen: &mut Self,
        _: &ext_session_lock_v1::ExtSessionLockV1,
        event: ext_session_lock_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_session_lock_v1::Event::Locked => screen.locked(),
            ext_session_lock_v1::Event::Finished => screen.is_finished = true,
            _ => {}
        }
    }
}

impl Dispatch<ext_session_lock_surface_v1::ExtSessionLockSurfaceV1, u32> for Screen {
    fn event(
        screen: &mut Self,
        _: &ext_session_lock_surface_v1::ExtSessionLockSurfaceV1,
        event: ext_session_lock_surface_v1::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_session_lock_surface_v1::Event::Configure {
            serial,
            width,
            height,
        } = event
        {
            let size = |side: u32| i32::try_from(side).unwrap_or(1).max(1);
            screen.configure(*name, serial, size(width), size(height));
        }
    }
}

impl Dispatch<wl_callback::WlCallback, u32> for Screen {
    fn event(
        screen: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let output = screen
            .outputs
            .iter_mut()
            .find(|output| output.name == *name);
        if let Some(shown) = output.and_then(|output| output.shown.as_mut()) {
            shown.is_waiting = false;
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for Screen {
    fn event(
        _: &mut Self,
        buffer: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            buffer.destroy();
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Screen {
    fn event(
        screen: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        (): &(),
        _: &Connection,
        handle: &QueueHandle<Self>,
    ) {
        let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(has),
        } = event
        else {
            return;
        };
        match has.contains(wl_seat::Capability::Keyboard) {
            true if screen.keyboard.is_none() => {
                screen.keyboard = Some(seat.get_keyboard(handle, ()));
            }
            true => {}
            false => {
                screen.keys.release_all();
                if let Some(keyboard) = screen.keyboard.take() {
                    keyboard.release();
                }
            }
        }
        match has.contains(wl_seat::Capability::Pointer) {
            true if screen.pointer.is_none() => {
                screen.pointer = Some(seat.get_pointer(handle, ()));
            }
            true => {}
            false => {
                if let Some(pointer) = screen.pointer.take() {
                    pointer.release();
                }
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Screen {
    fn event(
        screen: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap {
                format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
                fd,
                size,
            } => match read_keymap(fd, size) {
                Ok(text) => screen.keys.set_keymap(text),
                Err(err) => say!("cannot read the keymap: {err}"),
            },
            wl_keyboard::Event::Leave { .. } => screen.keys.release_all(),
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                let keys = &mut screen.keys;
                keys.set_modifiers(mods_depressed, mods_latched, mods_locked, group);
            }
            wl_keyboard::Event::RepeatInfo { rate, delay } => screen.keys.set_repeat(rate, delay),
            wl_keyboard::Event::Key { key, state, .. } => match state {
                // Before that, it was meant for a window.
                WEnum::Value(wl_keyboard::KeyState::Pressed) if screen.is_locked => {
                    let now = Now::read();
                    if let Some(key) = screen.keys.press(key, now.boot) {
                        screen.key(key, now);
                    }
                }
                WEnum::Value(wl_keyboard::KeyState::Released) => screen.keys.release(key),
                _ => {}
            },
            _ => {}
        }
    }
}

fn read_keymap(memory: OwnedFd, size: u32) -> io::Result<String> {
    if size > LONGEST_KEYMAP {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    let mut text = vec![0; size as usize];
    std::fs::File::from(memory).read_exact_at(&mut text, 0)?;
    let end = text.iter().position(|byte| *byte == 0);
    text.truncate(end.unwrap_or(text.len()));
    String::from_utf8(text).map_err(io::Error::other)
}

impl Dispatch<wl_pointer::WlPointer, ()> for Screen {
    fn event(
        _: &mut Self,
        pointer: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // There is nothing to click on.
        if let wl_pointer::Event::Enter { serial, .. } = event {
            pointer.set_cursor(serial, None, 0, 0);
        }
    }
}

delegate_noop!(Screen: wl_compositor::WlCompositor);
delegate_noop!(Screen: wl_subcompositor::WlSubcompositor);
delegate_noop!(Screen: wl_subsurface::WlSubsurface);
delegate_noop!(Screen: wl_shm_pool::WlShmPool);
delegate_noop!(Screen: wp_viewporter::WpViewporter);
delegate_noop!(Screen: wp_viewport::WpViewport);
delegate_noop!(Screen: ext_session_lock_manager_v1::ExtSessionLockManagerV1);
delegate_noop!(Screen: ignore wl_surface::WlSurface);
delegate_noop!(Screen: ignore wl_output::WlOutput);
delegate_noop!(Screen: ignore wl_shm::WlShm);
