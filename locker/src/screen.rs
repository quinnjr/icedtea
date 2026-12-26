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
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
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
pub const TURN: u32 = 10;
/// The longest keymap that is read.
const LONGEST_KEYMAP: u32 = 4 << 20;
/// The most pixels of a buffer, which is 16384 by 8192.
const MOST_PIXELS: i32 = 1 << 27;

/// Lock the session, and return once the user has unlocked it. An error leaves it locked.
pub fn lock(setup: &Setup, starts: &Starts) -> io::Result<()> {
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
    seat: Option<(u32, wl_seat::WlSeat)>,
    /// Each that there is, with its version, whichever is used.
    seats: Vec<(u32, u32)>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    outputs: Vec<Output>,

    lock: Option<ext_session_lock_v1::ExtSessionLockV1>,
    is_plain: bool,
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
            seats: Vec::new(),
            keyboard: None,
            pointer: None,
            outputs: Vec::new(),
            lock: None,
            is_plain,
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

    /// Now Enter counts, the next one that was read along with this as well.
    fn locked(&mut self) {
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
        let painted = pixels_of(across, down).and_then(|count| {
            let one = (0xff00_0000 | paint::BACKGROUND).to_le_bytes();
            buffer(&shm, &self.handle, &one.repeat(count), across, down)
        });
        match painted {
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
        self.flow.standing()
    }

    /// Of several seats, the first that there is has the keyboard that counts.
    fn take_seat(&mut self, registry: &wl_registry::WlRegistry) {
        if self.seat.is_none()
            && let Some((name, version)) = self.seats.first()
        {
            let seat = registry.bind(*name, (*version).min(7), &self.handle, ());
            self.seat = Some((*name, seat));
        }
    }

    fn remove_seat(&mut self, name: u32, registry: &wl_registry::WlRegistry) {
        self.seats.retain(|(seat, _)| *seat != name);
        if let Some((_, seat)) = self.seat.take_if(|(seat, _)| *seat == name) {
            self.drop_keyboard();
            self.drop_pointer();
            // Before that it cannot be given back.
            if seat.version() >= 5 {
                seat.release();
            }
            self.take_seat(registry);
        }
    }

    fn drop_keyboard(&mut self) {
        self.keys.release_all();
        if let Some(keyboard) = self.keyboard.take()
            && keyboard.version() >= 3
        {
            keyboard.release();
        }
    }

    fn drop_pointer(&mut self) {
        if let Some(pointer) = self.pointer.take()
            && pointer.version() >= 3
        {
            pointer.release();
        }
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

/// How many there are, if that is a size of an output.
fn pixels_of(width: i32, height: i32) -> io::Result<usize> {
    let count = width.checked_mul(height).filter(|it| *it <= MOST_PIXELS);
    let count = count.and_then(|count| usize::try_from(count).ok());
    count.ok_or_else(|| io::Error::other(format!("{width} by {height} pixels")))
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
                screen.remove_seat(name, registry);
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
            "wl_seat" => {
                screen.seats.push((name, version));
                screen.take_seat(registry);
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
            false => screen.drop_keyboard(),
        }
        match has.contains(wl_seat::Capability::Pointer) {
            true if screen.pointer.is_none() => {
                screen.pointer = Some(seat.get_pointer(handle, ()));
            }
            true => {}
            false => screen.drop_pointer(),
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
                // What is held as the keyboard comes here was pressed for a window, and is not told
                // like this.
                WEnum::Value(wl_keyboard::KeyState::Pressed) => {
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

/// With a connection whose other end is there and says nothing: a test does, by what it calls.
#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;

    use super::*;
    use crate::keys::tests::{BACKSPACE, ENTER, Q, keys};

    struct Test {
        screen: Screen,
        connection: Connection,
        queue: EventQueue<Screen>,
        registry: wl_registry::WlRegistry,
        _compositor: UnixStream,
    }

    impl Test {
        fn new(globals: &[&str]) -> Self {
            let (here, there) = UnixStream::pair().expect("a pair of sockets");
            let connection = Connection::from_socket(here).expect("a connection");
            let queue = connection.new_event_queue();
            let registry = connection.display().get_registry(&queue.handle(), ());
            let screen = Screen::new(&Setup::default(), false, queue.handle());
            let mut test = Self {
                screen: screen.expect("a screen"),
                connection,
                queue,
                registry,
                _compositor: there,
            };
            for (name, interface) in (100..).zip(globals) {
                test.add(name, interface);
            }
            test
        }

        /// The compositor says this of that object.
        fn hears<I, U>(&mut self, object: &I, event: I::Event, data: &U)
        where
            I: Proxy,
            Screen: Dispatch<I, U>,
        {
            let handle = self.queue.handle();
            Screen::event(
                &mut self.screen,
                object,
                event,
                data,
                &self.connection,
                &handle,
            );
        }

        fn add(&mut self, name: u32, interface: &str) {
            let event = wl_registry::Event::Global {
                name,
                interface: interface.to_string(),
                version: 7,
            };
            self.hears(&self.registry.clone(), event, &());
        }

        fn remove(&mut self, name: u32) {
            let event = wl_registry::Event::GlobalRemove { name };
            self.hears(&self.registry.clone(), event, &());
        }

        /// The seat that is used has a keyboard, of the American layout.
        fn give_keyboard(&mut self) {
            let (_, seat) = self.screen.seat.clone().expect("a seat");
            let capabilities = WEnum::Value(wl_seat::Capability::Keyboard);
            self.hears(&seat, wl_seat::Event::Capabilities { capabilities }, &());
            self.screen.keys = keys("us", "");
        }

        fn keyboard(&mut self, event: wl_keyboard::Event) {
            let keyboard = self.screen.keyboard.clone().expect("a keyboard");
            self.hears(&keyboard, event, &());
        }

        fn press(&mut self, key: u32) {
            self.keyboard(wl_keyboard::Event::Key {
                serial: 0,
                time: 0,
                key,
                state: WEnum::Value(wl_keyboard::KeyState::Pressed),
            });
        }
    }

    // Mutation checks: hear of the lock only once all is read, or take what is held.
    #[test]
    fn enter_counts_from_the_very_event_that_says_locked() {
        let mut test = Test::new(&["ext_session_lock_manager_v1", "wl_seat"]);
        let manager = test.screen.manager.clone().expect("a manager");
        let lock = manager.lock(&test.queue.handle(), ());
        test.give_keyboard();
        let surface = wl_surface::WlSurface::inert(test.connection.backend().downgrade());
        // It was pressed for a window.
        test.keyboard(wl_keyboard::Event::Enter {
            serial: 0,
            surface,
            keys: Q.to_ne_bytes().to_vec(),
        });
        assert_eq!(test.screen.flow.dots(), 0);
        test.press(Q);
        test.press(ENTER);
        assert_eq!(test.screen.flow.dots(), 1);
        assert!(test.screen.asker.socket().is_none() && !test.screen.flow.is_busy());
        // Both are there at once, and nothing else is done in between.
        test.hears(&lock, ext_session_lock_v1::Event::Locked, &());
        test.press(ENTER);
        assert!(test.screen.asker.socket().is_some(), "a try has begun");
        assert_eq!(test.screen.flow.dots(), 0);
    }

    // Mutation checks: keep the seat, its keyboard or what is held, or bind none.
    #[test]
    fn a_seat_that_goes_leaves_its_place_to_the_next() {
        let mut test = Test::new(&[]);
        for name in [1, 2, 3] {
            test.add(name, "wl_seat");
        }
        let used = |test: &Test| test.screen.seat.as_ref().map(|(name, _)| *name);
        test.give_keyboard();
        test.press(BACKSPACE);
        assert!(test.screen.keys.due().is_some());
        test.remove(2);
        assert_eq!(used(&test), Some(1));
        assert!(test.screen.keyboard.is_some() && test.screen.keys.due().is_some());
        test.remove(1);
        assert_eq!(used(&test), Some(3));
        assert!(test.screen.keyboard.is_none() && test.screen.keys.due().is_none());
        test.give_keyboard();
        test.press(Q);
        assert_eq!(test.screen.flow.dots(), 1);
        test.remove(3);
        assert_eq!(used(&test), None);
        test.add(4, "wl_seat");
        assert_eq!(used(&test), Some(4));
    }

    #[test]
    fn no_size_is_too_much() {
        let surfaces = ["wl_compositor", "wl_subcompositor", "wl_shm"];
        let all = [&surfaces[..], &["wp_viewporter"]].concat();
        for (globals, is_stretched) in [(&surfaces[..], false), (&all, true)] {
            for (width, height, is_small) in [
                (640, 480, true),
                (0, 0, true),
                (16385, 8192, false),
                (65536, 65536, false),
                (i32::MAX as u32, i32::MAX as u32, false),
                (1 << 30, 4, false),
            ] {
                let mut test = Test::new(&[globals, &["ext_session_lock_manager_v1"]].concat());
                test.add(1, "wl_output");
                test.screen.take_lock().expect("a lock");
                let shown = test.screen.outputs[0].shown.as_ref().expect("a surface");
                let surface = shown.lock_surface.clone();
                let event = ext_session_lock_surface_v1::Event::Configure {
                    serial: 0,
                    width,
                    height,
                };
                test.hears(&surface, event, &1);
                let shown = test.screen.outputs[0].shown.as_ref().expect("a surface");
                let is_painted = is_small || is_stretched;
                assert_eq!(shown.is_configured, is_painted, "{width} by {height}");
            }
        }
    }
}
