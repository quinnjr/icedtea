//! The lock itself: the Wayland connection, a surface for each output, and the loop.

use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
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
    wl_seat, wl_shm, wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface, wl_touch,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::ext::session_lock::v1::client::{
    ext_session_lock_manager_v1, ext_session_lock_surface_v1, ext_session_lock_v1,
};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1, wp_cursor_shape_manager_v1,
};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1, wp_fractional_scale_v1,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};

use crate::Setup;
use crate::attempt::Attempts;
use crate::calendar::{Clock, Moment};
use crate::face::{self, Face, Image, Panel};
use crate::flow::{Flow, Key, Outcome};
use crate::keys::Keys;
use crate::look::{self, Found, Look, Picture};
use crate::paint::{self, View};
use crate::starts::Starts;
use crate::sys::{self, Now};

/// How many seconds a turn of the loop may take. One that hangs, as on a file of a mount that does
/// not answer, ends the program, and the daemon starts another.
pub const TURN: u32 = 10;
/// The longest keymap that is read.
const LONGEST_KEYMAP: u32 = 4 << 20;
/// How long the pointer shows after it has moved.
const POINTER: Duration = Duration::from_secs(5);
/// Between the panel and the edges of the output, at least.
const MARGIN: i32 = 12;
/// The most that is heard of `--look` at a time, so that it keeps nobody from typing.
const AT_ONCE: usize = 8;
/// A scale of 1, as the compositor says it.
const ONE: u32 = 120;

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
    let look = screen.full.as_ref().and_then(|full| full.look.socket());
    let minute = screen.full.as_ref().map(|full| full.clock.minute());
    let others = [screen.asker.socket(), look, minute];
    let others = others.iter().flatten();
    any.extend(others.map(|other| PollFd::new(other, PollFlags::IN)));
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
    /// In whole numbers, for a compositor that has no others.
    scale: i32,
    shown: Option<Shown>,
}

/// What there is on an output.
struct Shown {
    surface: wl_surface::WlSurface,
    lock_surface: ext_session_lock_surface_v1::ExtSessionLockSurfaceV1,
    viewport: Option<wp_viewport::WpViewport>,
    fraction: Option<wp_fractional_scale_v1::WpFractionalScaleV1>,
    /// In units of 1/120.
    scale: Option<u32>,
    /// How large the output is, once the compositor has said so.
    size: Option<(i32, i32)>,
    layers: [Layer; 3],
}

/// Which of the layers of an output, from the lowest on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    Dim,
    Clock,
    Panel,
}

impl Place {
    const ALL: [Place; 3] = [Place::Dim, Place::Clock, Place::Panel];
}

/// A small surface above the picture, so that a key has only that painted again.
struct Layer {
    surface: wl_surface::WlSurface,
    place: wl_subsurface::WlSubsurface,
    viewport: Option<wp_viewport::WpViewport>,
    /// The compositor will say when it wants another frame.
    is_waiting: bool,
    painted: Option<(Content, Fit)>,
    /// That is out of date, whatever is to be there.
    is_stale: bool,
}

/// What a layer shows.
#[derive(Clone, PartialEq)]
enum Content {
    Plain(View),
    Dim,
    Clock(Moment),
    Panel(Panel),
}

/// How it is to be there on an output.
#[derive(Clone, Copy, PartialEq)]
struct Fit {
    size: (i32, i32),
    /// Pixels for each unit.
    scale: f32,
    /// How much smaller than it is meant all is, on an output with too little room.
    shrink: f32,
}

impl Fit {
    fn of(size: (i32, i32), scale: u32) -> Self {
        let room = |side: i32, needed: i32| side as f32 / needed as f32;
        let needed = [face::PANEL, face::PANEL_HEIGHT].map(|side| side + 2 * MARGIN);
        let shrink = room(size.0, needed[0]).min(room(size.1, needed[1]));
        Self {
            size,
            scale: scale as f32 / ONE as f32,
            shrink: shrink.min(1.0),
        }
    }

    /// From the size that something is meant to have to that on the output.
    fn on_output(&self, side: i32) -> i32 {
        ((side as f32 * self.shrink).ceil() as i32).max(1)
    }

    /// Where the upper left corner goes of what is so large there.
    fn corner(&self, place: Place, width: i32, height: i32) -> (i32, i32) {
        let (across, down) = self.size;
        let margin = |side: i32| (side as f32 * self.shrink) as i32;
        match place {
            Place::Dim => (0, 0),
            Place::Clock => (margin(48), (down - margin(44) - height).max(0)),
            Place::Panel => {
                // Above the middle, but all of it.
                let top = (i64::from(down) * 170 / 700) as i32;
                (
                    (across - width) / 2,
                    top.min(down - height - margin(MARGIN)).max(0),
                )
            }
        }
    }
}

/// How many pixels an output of this size and scale has.
fn pixels_across(size: (i32, i32), scale: u32) -> (u32, u32) {
    let side = |side: i32| {
        let side = u64::from(side.unsigned_abs()) * u64::from(scale) + u64::from(ONE / 2);
        u32::try_from(side / u64::from(ONE)).unwrap_or(u32::MAX)
    };
    (side(size.0), side(size.1))
}

/// All that the plain version does without.
struct Full {
    face: Face,
    clock: Clock,
    look: Look,
    pictures: Vec<Picture>,
}

/// Where the pointer is.
struct At {
    surface: wl_surface::WlSurface,
    serial: u32,
    x: f64,
    y: f64,
    /// Until then it shows.
    until: Option<Duration>,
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
    fractions: Option<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1>,
    cursors: Option<wp_cursor_shape_manager_v1::WpCursorShapeManagerV1>,
    manager: Option<ext_session_lock_manager_v1::ExtSessionLockManagerV1>,
    seat: Option<(u32, wl_seat::WlSeat)>,
    /// Each that there is, with its version, whichever is used.
    seats: Vec<(u32, u32)>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    cursor: Option<wp_cursor_shape_device_v1::WpCursorShapeDeviceV1>,
    at: Option<At>,
    touch: Option<wl_touch::WlTouch>,
    outputs: Vec<Output>,

    lock: Option<ext_session_lock_v1::ExtSessionLockV1>,
    is_plain: bool,
    /// It is to look like the desktop.
    has_look: bool,
    full: Option<Full>,
    look_for: Setup,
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
            fractions: None,
            cursors: None,
            manager: None,
            seat: None,
            seats: Vec::new(),
            keyboard: None,
            pointer: None,
            cursor: None,
            at: None,
            touch: None,
            outputs: Vec::new(),
            lock: None,
            is_plain,
            has_look: !(is_plain || setup.is_plain),
            full: None,
            look_for: setup.clone(),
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
            // SAFETY: there is one thread.
            unsafe {
                sys::keep_variables(|name| self.look_for.is_for_plain(name));
            }
        }
        self.keys.load_compose();
        self.flow.locked();
        // What needs a scaler has it in every compositor of ours.
        if self.has_look && self.viewporter.is_some() {
            match Clock::new() {
                Ok(clock) => {
                    let mut look = Look::new(&self.look_for, Now::read().boot);
                    for size in self.outputs.iter().filter_map(Output::pixels) {
                        look.want(size.0, size.1, Duration::ZERO);
                    }
                    self.full = Some(Full {
                        face: Face::new(),
                        clock,
                        look,
                        pictures: Vec::new(),
                    });
                }
                Err(err) => {
                    say!("no clock, and so the plain version: {err}");
                    self.has_look = false;
                }
            }
        }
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
        let fractions = self.fractions.as_ref().filter(|_| viewport.is_some());
        let fraction = fractions.map(|it| it.get_fractional_scale(&surface, &self.handle, name));
        let layers = Place::ALL.map(|_| {
            let layer = compositor.create_surface(&self.handle, ());
            let place = subcompositor.get_subsurface(&layer, &surface, &self.handle, ());
            place.set_desync();
            let viewport = viewporter.map(|it| it.get_viewport(&layer, &self.handle, ()));
            Layer {
                surface: layer,
                place,
                viewport,
                is_waiting: false,
                painted: None,
                is_stale: false,
            }
        });
        output.shown = Some(Shown {
            surface,
            lock_surface,
            viewport,
            fraction,
            scale: None,
            size: None,
            layers,
        });
    }

    /// The output has this size now.
    fn configure(&mut self, name: u32, serial: u32, width: i32, height: i32) {
        let output = self.outputs.iter_mut().find(|output| output.name == name);
        let Some(shown) = output.and_then(|output| output.shown.as_mut()) else {
            return;
        };
        shown.lock_surface.ack_configure(serial);
        shown.size = Some((width, height));
        self.fill(name);
    }

    /// This output has another size or scale.
    fn rescale(&mut self, name: u32, set: impl FnOnce(&mut Output)) {
        let Some(output) = self.outputs.iter_mut().find(|output| output.name == name) else {
            return;
        };
        let before = output.pixels();
        set(output);
        if before != output.pixels() {
            self.fill(name);
        }
    }

    /// Have the picture on all of an output, or one colour as long as there is none for it.
    fn fill(&mut self, name: u32) {
        self.forget_pictures();
        let Some(output) = self.outputs.iter_mut().find(|output| output.name == name) else {
            return;
        };
        let pixels = output.pixels();
        let (Some(shm), Some(pixels), Some(shown)) = (&self.shm, pixels, &mut output.shown) else {
            return;
        };
        let Some((width, height)) = shown.size else {
            return;
        };
        let mut picture = None;
        if let Some(full) = &mut self.full {
            full.look.want(pixels.0, pixels.1, Now::read().boot);
            let is_it = |it: &&Picture| (it.width, it.height) == pixels;
            picture = full.pictures.iter().find(is_it);
        }
        // One pixel is enough where it can be stretched. It is the one in the middle of nine, as
        // some renderers mix what is at the edge of a buffer with what is not there.
        let (across, down) = match (&shown.viewport, picture) {
            (Some(viewport), Some(picture)) => {
                viewport.set_source(-1.0, -1.0, -1.0, -1.0);
                viewport.set_destination(width, height);
                (picture.width as i32, picture.height as i32)
            }
            (Some(viewport), None) => {
                viewport.set_source(1.0, 1.0, 1.0, 1.0);
                viewport.set_destination(width, height);
                (3, 3)
            }
            (None, _) => (width, height),
        };
        let painted = match picture {
            Some(picture) => {
                let format = wl_shm::Format::Xrgb8888;
                buffer_of(
                    shm,
                    &self.handle,
                    picture.memory.as_fd(),
                    across,
                    down,
                    format,
                )
            }
            None => pixels_of(across, down).and_then(|count| {
                let one = (0xff00_0000 | paint::BACKGROUND).to_le_bytes();
                buffer(shm, &self.handle, &one.repeat(count), across, down)
            }),
        };
        match painted {
            Ok(buffer) => shown.surface.attach(Some(&buffer), 0, 0),
            Err(err) => {
                say!("cannot paint: {err}");
                shown.size = None;
                return;
            }
        }
        shown.surface.damage_buffer(0, 0, across, down);
        shown.surface.commit();
    }

    /// Hear what `--look` has found.
    fn look(&mut self, now: Duration) {
        let Some(full) = &mut self.full else {
            return;
        };
        full.look.tick(now);
        let mut filled = Vec::new();
        for _ in 0..AT_ONCE {
            let Some(found) = full.look.hear(now) else {
                break;
            };
            match found {
                Found::Colors(colors) => full.face.colors = colors,
                Found::Name(name) => full.face.name = name,
                Found::Picture(picture) => {
                    let size = (picture.width, picture.height);
                    // One for a size that no output has any more is only in the way.
                    let mut sizes = self.outputs.iter().map(Output::pixels);
                    if !sizes.any(|it| it == Some(size)) {
                        continue;
                    }
                    full.pictures.retain(|it| (it.width, it.height) != size);
                    full.pictures.push(picture);
                    filled.push(size);
                }
                Found::Done | Found::Changed => {}
            }
            // Those have it in them, and are not told of it.
            for shown in self.outputs.iter_mut().filter_map(|it| it.shown.as_mut()) {
                shown.layers[Place::Panel as usize].is_stale = true;
            }
        }
        for size in filled {
            let is_it = |output: &&Output| output.pixels() == Some(size);
            let names: Vec<u32> = self
                .outputs
                .iter()
                .filter(is_it)
                .map(|it| it.name)
                .collect();
            for name in names {
                self.fill(name);
            }
        }
    }

    /// Something was clicked or touched.
    fn click(&mut self, surface: &wl_surface::WlSurface, x: f64, y: f64) {
        let shown = self
            .outputs
            .iter()
            .filter_map(|output| output.shown.as_ref());
        let is_button = shown.into_iter().any(|shown| {
            let panel = &shown.layers[Place::Panel as usize];
            let shrink = match &panel.painted {
                Some((Content::Panel(_), fit)) => f64::from(fit.shrink),
                _ => return false,
            };
            panel.surface == *surface && face::is_button(x / shrink, y / shrink)
        });
        let key = if is_button { Key::Enter } else { Key::Other };
        self.key(key, Now::read());
    }

    fn move_pointer(&mut self, x: f64, y: f64, now: Duration) {
        let Some(at) = &mut self.at else {
            return;
        };
        (at.x, at.y) = (x, y);
        if let Some(cursor) = &self.cursor {
            if at.until.is_none() {
                cursor.set_shape(at.serial, wp_cursor_shape_device_v1::Shape::Default);
            }
            at.until = Some(now + POINTER);
        }
    }

    fn hide_pointer(&mut self, now: Duration) {
        if let Some(at) = &mut self.at
            && at.until.is_some_and(|until| now >= until)
        {
            at.until = None;
            if let Some(pointer) = &self.pointer {
                pointer.set_cursor(at.serial, None, 0, 0);
            }
        }
    }

    /// When [`Self::turn`] has something to do.
    fn due(&self) -> Option<Duration> {
        let look = self.full.as_ref().and_then(|full| full.look.due());
        let pointer = self.at.as_ref().and_then(|at| at.until);
        let all = [self.flow.due(), self.keys.due(), look, pointer];
        all.into_iter().flatten().min()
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
        self.hide_pointer(now.boot);
        self.look(now.boot);
        if let Some(full) = &mut self.full
            && let Err(err) = full.clock.tick()
        {
            say!("the clock stands still: {err}");
        }
        if self.flow.shown().is_none()
            && let Some(full) = &mut self.full
        {
            full.face.forget();
        }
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
            self.drop_touch();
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

    fn drop_touch(&mut self) {
        if let Some(touch) = self.touch.take()
            && touch.version() >= 3
        {
            touch.release();
        }
    }

    fn drop_pointer(&mut self) {
        self.at = None;
        if let Some(cursor) = self.cursor.take() {
            cursor.destroy();
        }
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

    /// What there is to show in each of the places.
    fn contents(&self) -> [Option<Content>; 3] {
        let is_caps_lock_on = self.keys.is_caps_lock_on();
        match &self.full {
            None if !self.has_look || self.viewporter.is_none() => {
                let view = View::of(&self.flow, is_caps_lock_on);
                [None, None, Some(Content::Plain(view))]
            }
            // It is not locked yet, and no font was read.
            None => [None, None, None],
            Some(_) if self.flow.is_awake() => {
                let layout = self.keys.layout();
                let panel = Panel::of(&self.flow, is_caps_lock_on, layout.as_deref());
                [Some(Content::Dim), None, Some(Content::Panel(panel))]
            }
            Some(full) => [None, Some(Content::Clock(full.clock.now().clone())), None],
        }
    }

    fn paint(&mut self) {
        let contents = self.contents();
        let Some(shm) = &self.shm else {
            return;
        };
        // Outputs of the same scale have the same picture.
        let mut last: [Option<(Fit, Option<Image>)>; 3] = [None, None, None];
        for output in &mut self.outputs {
            let scale = output.scale();
            let Some(shown) = &mut output.shown else {
                continue;
            };
            let Some(size) = shown.size else {
                continue;
            };
            let fit = Fit::of(size, scale);
            let mut is_moved = false;
            for (place, content) in Place::ALL.into_iter().zip(&contents) {
                let layer = &mut shown.layers[place as usize];
                let Some(content) = content else {
                    if layer.painted.take().is_some() {
                        layer.surface.attach(None, 0, 0);
                        layer.surface.commit();
                        layer.is_waiting = false;
                    }
                    continue;
                };
                let is_it = |(is, at): &(Content, Fit)| is == content && *at == fit;
                let is_there = !layer.is_stale && layer.painted.as_ref().is_some_and(is_it);
                if layer.is_waiting || is_there {
                    continue;
                }
                let last = &mut last[place as usize];
                let is_same = |(at, _): &(Fit, Option<Image>)| {
                    (at.scale, at.shrink) == (fit.scale, fit.shrink)
                };
                if !last.as_ref().is_some_and(is_same) {
                    let face = self.full.as_mut().map(|full| &mut full.face);
                    *last = Some((fit, image_of(content, face, fit)));
                }
                let Some((_, Some(image))) = last else {
                    say!("cannot paint: there is no memory for it");
                    continue;
                };
                let (across, down) = (image.across, image.down);
                match buffer(shm, &self.handle, &image.pixels, across, down) {
                    Ok(buffer) => layer.surface.attach(Some(&buffer), 0, 0),
                    Err(err) => {
                        say!("cannot paint: {err}");
                        continue;
                    }
                }
                let (width, height) = match content {
                    Content::Plain(_) => (image.width, image.height),
                    Content::Dim => size,
                    _ => (fit.on_output(image.width), fit.on_output(image.height)),
                };
                if let Some(viewport) = &layer.viewport {
                    if *content == Content::Dim {
                        viewport.set_source(1.0, 1.0, 1.0, 1.0);
                    }
                    viewport.set_destination(width, height);
                }
                let (left, top) = match content {
                    Content::Plain(_) => ((size.0 - width) / 2, (size.1 - height) / 2),
                    _ => fit.corner(place, width, height),
                };
                layer.place.set_position(left, top);
                is_moved |= layer.painted.as_ref().is_none_or(|(_, at)| *at != fit)
                    || matches!(content, Content::Clock(_));
                layer.surface.damage_buffer(0, 0, across, down);
                let frame = (output.name, place);
                layer.surface.frame(&self.handle, frame);
                layer.surface.commit();
                layer.is_waiting = true;
                layer.painted = Some((content.clone(), fit));
                layer.is_stale = false;
            }
            if is_moved {
                // Where they are is told along with what is below them.
                shown.surface.commit();
            }
        }
    }

    fn remove_output(&mut self, name: u32) {
        let Some(index) = self.outputs.iter().position(|output| output.name == name) else {
            return;
        };
        let output = self.outputs.remove(index);
        if let Some(shown) = output.shown {
            for layer in shown.layers {
                if let Some(viewport) = layer.viewport {
                    viewport.destroy();
                }
                layer.place.destroy();
                layer.surface.destroy();
            }
            if let Some(fraction) = shown.fraction {
                fraction.destroy();
            }
            if let Some(viewport) = shown.viewport {
                viewport.destroy();
            }
            shown.lock_surface.destroy();
            shown.surface.destroy();
        }
        output.output.release();
        self.forget_pictures();
    }

    /// Those that are for a size that no output has any more go.
    fn forget_pictures(&mut self) {
        let outputs = &self.outputs;
        if let Some(full) = &mut self.full {
            let is_there = |size| outputs.iter().any(|output| output.pixels() == Some(size));
            full.look.keep(is_there);
            full.pictures.retain(|it| is_there((it.width, it.height)));
        }
    }
}

impl Output {
    /// In units of 1/120.
    fn scale(&self) -> u32 {
        let whole = u32::try_from(self.scale).unwrap_or(1).clamp(1, 16) * ONE;
        let shown = self.shown.as_ref();
        shown.and_then(|shown| shown.scale).unwrap_or(whole)
    }

    /// How many it has, once its size is known.
    fn pixels(&self) -> Option<(u32, u32)> {
        let size = self.shown.as_ref()?.size?;
        Some(pixels_across(size, self.scale()))
    }
}

/// What a layer looks like. `None` if there is no memory for it.
fn image_of(content: &Content, face: Option<&mut Face>, fit: Fit) -> Option<Image> {
    let scale = fit.scale * fit.shrink;
    match content {
        Content::Plain(view) => Some(Image {
            width: paint::WIDTH,
            height: paint::HEIGHT,
            across: paint::WIDTH,
            down: paint::HEIGHT,
            pixels: view.paint(),
        }),
        Content::Dim => {
            let part = |part: u8| (f32::from(part) * face::DIM_BY).round() as u8;
            let [r, g, b] = face::DIM.0.map(part);
            Some(Image {
                width: 1,
                height: 1,
                across: 3,
                down: 3,
                pixels: [b, g, r, part(0xff)].repeat(9),
            })
        }
        Content::Clock(moment) => face?.clock(moment, scale),
        Content::Panel(panel) => face?.panel(panel, scale),
    }
}

/// How many there are, if that is a size of an output.
fn pixels_of(width: i32, height: i32) -> io::Result<usize> {
    let count = width.checked_mul(height);
    let count = count.and_then(|count| usize::try_from(count).ok());
    let count = count.filter(|count| *count as u64 <= look::MOST_PIXELS);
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
    let format = wl_shm::Format::Argb8888;
    buffer_of(shm, handle, memory.as_fd(), width, height, format)
}

/// A buffer of the pixels in `memory`.
fn buffer_of(
    shm: &wl_shm::WlShm,
    handle: &QueueHandle<Screen>,
    memory: BorrowedFd<'_>,
    width: i32,
    height: i32,
    format: wl_shm::Format,
) -> io::Result<wl_buffer::WlBuffer> {
    let size = pixels_of(width, height)? * 4;
    let size = i32::try_from(size).map_err(io::Error::other)?;
    let pool = shm.create_pool(memory, size, handle, ());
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
            "wp_fractional_scale_manager_v1" => {
                screen.fractions = Some(registry.bind(name, 1, handle, ()));
            }
            "wp_cursor_shape_manager_v1" => {
                screen.cursors = Some(registry.bind(name, 1, handle, ()));
            }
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
                    output: registry.bind(name, 3, handle, name),
                    scale: 1,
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

impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, u32> for Screen {
    fn event(
        screen: &mut Self,
        _: &wp_fractional_scale_v1::WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            screen.rescale(*name, |output| {
                if let Some(shown) = &mut output.shown {
                    shown.scale = Some(scale.clamp(ONE / 4, ONE * 16));
                }
            });
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for Screen {
    fn event(
        screen: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Scale { factor } = event {
            screen.rescale(*name, |output| output.scale = factor);
        }
    }
}

impl Dispatch<wl_callback::WlCallback, (u32, Place)> for Screen {
    fn event(
        screen: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        (name, place): &(u32, Place),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let output = screen
            .outputs
            .iter_mut()
            .find(|output| output.name == *name);
        if let Some(shown) = output.and_then(|output| output.shown.as_mut()) {
            shown.layers[*place as usize].is_waiting = false;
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
                let pointer = seat.get_pointer(handle, ());
                let cursors = screen.cursors.as_ref();
                screen.cursor = cursors.map(|it| it.get_pointer(&pointer, handle, ()));
                screen.pointer = Some(pointer);
            }
            true => {}
            false => screen.drop_pointer(),
        }
        match has.contains(wl_seat::Capability::Touch) {
            true if screen.touch.is_none() => screen.touch = Some(seat.get_touch(handle, ())),
            true => {}
            false => screen.drop_touch(),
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
        screen: &mut Self,
        pointer: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface,
                surface_x: x,
                surface_y: y,
            } => {
                let now = Now::read().boot;
                let until = screen.at.take().and_then(|at| at.until);
                screen.at = Some(At {
                    surface,
                    serial,
                    x,
                    y,
                    until: None,
                });
                // From one of our own to the next it goes on as it was.
                match until.filter(|until| *until > now) {
                    Some(_) => screen.move_pointer(x, y, now),
                    None => pointer.set_cursor(serial, None, 0, 0),
                }
            }
            wl_pointer::Event::Motion {
                surface_x: x,
                surface_y: y,
                ..
            } => screen.move_pointer(x, y, Now::read().boot),
            wl_pointer::Event::Button {
                state: WEnum::Value(wl_pointer::ButtonState::Pressed),
                ..
            } => {
                let at = screen.at.as_ref();
                if let Some((surface, x, y)) = at.map(|at| (at.surface.clone(), at.x, at.y)) {
                    screen.click(&surface, x, y);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_touch::WlTouch, ()> for Screen {
    fn event(
        screen: &mut Self,
        _: &wl_touch::WlTouch,
        event: wl_touch::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_touch::Event::Down { surface, x, y, .. } = event {
            screen.click(&surface, x, y);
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
delegate_noop!(Screen: wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1);
delegate_noop!(Screen: wp_cursor_shape_manager_v1::WpCursorShapeManagerV1);
delegate_noop!(Screen: wp_cursor_shape_device_v1::WpCursorShapeDeviceV1);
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

    /// Each picture has a descriptor and much memory, so there is one for each size that an output
    /// has now, whatever `--look` sends and however often that changes.
    // Mutation checks: keep any picture; drop none at another size; hear all that there is.
    #[test]
    fn there_are_no_more_pictures_than_outputs() {
        let globals = [
            "ext_session_lock_manager_v1",
            "wl_compositor",
            "wl_subcompositor",
            "wl_shm",
            "wp_viewporter",
            "wl_output",
            "wl_output",
        ];
        let mut test = Test::new(&globals);
        test.screen.take_lock().expect("the lock");
        let (look, socket) = crate::look::tests::running();
        test.screen.full = Some(Full {
            face: Face::new(),
            clock: Clock::new().expect("a clock"),
            look,
            pictures: Vec::new(),
        });
        let sizes = |test: &Test| {
            let full = test.screen.full.as_ref().expect("the look");
            let sizes = full.pictures.iter().map(|it| (it.width, it.height));
            sizes.collect::<Vec<_>>()
        };
        let now = Duration::ZERO;
        test.screen.configure(105, 0, 10, 10);
        test.screen.configure(106, 0, 20, 10);
        for (width, height) in [(10, 10), (30, 10), (20, 10), (10, 10)] {
            crate::look::tests::send_picture(&socket, width, height);
        }
        test.screen.look(now);
        assert_eq!(sizes(&test), [(20, 10), (10, 10)]);
        test.screen.configure(105, 0, 11, 10);
        assert_eq!(sizes(&test), [(20, 10)]);
        test.screen.rescale(106, |output| output.scale = 2);
        assert_eq!(sizes(&test), []);
        for _ in 0..AT_ONCE {
            crate::look::tests::send_picture(&socket, 30, 10);
        }
        crate::look::tests::send_picture(&socket, 11, 10);
        test.screen.look(now);
        assert_eq!(sizes(&test), [], "the keys have their turn");
        test.screen.look(now);
        assert_eq!(sizes(&test), [(11, 10)]);
        test.remove(105);
        assert_eq!(sizes(&test), []);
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
                assert_eq!(shown.size.is_some(), is_painted, "{width} by {height}");
            }
        }
    }
}
