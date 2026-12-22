//! What keeps a locked session locked when a process goes away.
//!
//! `wlr` covers the locker: one that dies leaves the session locked. The
//! compositor itself is covered here. A [`LockRecord`] outlives a crash, and a
//! compositor that finds the session was locked takes the lock again, with a
//! [`BootLock`], before any client is served.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{DirBuilderExt as _, FileExt as _, OpenOptionsExt as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use wayland_client::protocol::wl_registry;
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
use wayland_protocols::ext::session_lock::v1::client::{
    ext_session_lock_manager_v1::ExtSessionLockManagerV1, ext_session_lock_v1::ExtSessionLockV1,
};

use icedtea_contract::{LockScreenState, Rectangle};

use crate::state::State;

/// The record's file, in the unit's runtime directory.
const RECORD: &str = "session-lock";
/// Both states are as long as each other, so that one is written over the other
/// in place: that needs no space, and so does not fail for want of it.
const LOCKED: &[u8; 8] = b"locked  ";
const UNLOCKED: &[u8; 8] = b"unlocked";

/// Whether the session is locked, for the compositor that is started after a
/// crash of this one.
///
/// It lives in the `RuntimeDirectory=` of the compositor's unit, which only the
/// user can get into, and which systemd keeps while the unit is restarted and
/// removes when it ends: with the session, or a reboot.
#[derive(Debug, Default)]
pub struct LockRecord {
    path: Option<PathBuf>,
    file: Option<File>,
}

impl LockRecord {
    /// Open the record in `dir`, and tell whether the session was left locked.
    /// Only a record that says it was not, or none at all, means that it was
    /// not. Without a `dir` nothing restarts this compositor, and there is
    /// nothing to record.
    ///
    /// # Errors
    ///
    /// When there is to be a record, and it cannot be written: a crash would
    /// unlock the session.
    pub fn open(dir: Option<&Path>) -> io::Result<(Self, bool)> {
        let Some(dir) = dir else {
            return Ok((Self::default(), false));
        };
        let path = dir.join(RECORD);
        let locked = match std::fs::read(&path) {
            Ok(content) => content != UNLOCKED,
            Err(err) => err.kind() != io::ErrorKind::NotFound,
        };
        let mut record = Self {
            path: Some(path),
            file: None,
        };
        record.write(locked)?;
        Ok((record, locked))
    }

    /// Record that the session is locked, or no longer is.
    pub fn set(&mut self, locked: bool) {
        if let Err(err) = self.write(locked) {
            tracing::error!(%err, locked, "cannot record whether the session is locked");
        }
    }

    fn write(&mut self, locked: bool) -> io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        // Opened anew each time: a file that was removed is written to in vain.
        let opened = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path);
        let failed = match opened {
            Ok(file) => {
                self.file = Some(file);
                None
            }
            Err(err) => Some(err),
        };
        let state = if locked { LOCKED } else { UNLOCKED };
        if let Some(file) = &self.file {
            file.write_all_at(state, 0)?;
            file.set_len(state.len() as u64)?;
        }
        failed.map_or(Ok(()), Err)
    }
}

/// How long the display gets to answer its own client. It is in this process.
const PREPARE_BUDGET: Duration = Duration::from_secs(5);

/// A lock that this process takes on its own display.
///
/// `wlr` has no way to start out locked: only a client's lock request locks it.
/// So this is a client, whose request is the first one that the running display
/// gets to see. It then goes away without unlocking, like a locker that crashed,
/// which leaves the session locked and the place free for a real one.
#[derive(Debug)]
pub struct BootLock {
    connection: Connection,
    queue: EventQueue<Client>,
    client: Client,
}

#[derive(Debug, Default)]
struct Client {
    manager: Option<ExtSessionLockManagerV1>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Client {
    fn event(
        client: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _connection: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name, interface, ..
        } = event
            && interface == "ext_session_lock_manager_v1"
        {
            client.manager = Some(registry.bind(name, 1, queue, ()));
        }
    }
}

delegate_noop!(Client: ExtSessionLockManagerV1);
delegate_noop!(Client: ignore ExtSessionLockV1);

impl BootLock {
    /// Connect to `display`, through a socket in `dir` that nobody else learns
    /// of, and get as far as being able to ask for the lock.
    ///
    /// Call this before the display has any other socket, and before there is a
    /// second thread, which any connection to the bus starts: libwayland takes
    /// the directory of a socket from the environment.
    pub fn prepare(display: &wlr::Display, dir: &Path) -> io::Result<Self> {
        let private = PrivateDir::create(dir)?;
        let name = {
            let _runtime_dir = RuntimeDirSwap::to(&private.0);
            display.add_socket_auto().map_err(io::Error::other)?
        };
        let connection = Connection::from_socket(UnixStream::connect(private.0.join(name))?)
            .map_err(io::Error::other)?;
        let queue = connection.new_event_queue();
        connection.display().get_registry(&queue.handle(), ());
        let mut lock = Self {
            connection,
            queue,
            client: Client::default(),
        };
        let deadline = Instant::now() + PREPARE_BUDGET;
        while lock.client.manager.is_none() {
            if Instant::now() >= deadline {
                return Err(io::Error::other("no ext_session_lock_manager_v1"));
            }
            lock.turn(display)?;
        }
        Ok(lock)
    }

    /// Let the display and this client answer each other once.
    fn turn(&mut self, display: &wlr::Display) -> io::Result<()> {
        self.connection.flush().map_err(io::Error::other)?;
        display.event_loop().dispatch(1).map_err(io::Error::other)?;
        display.flush_clients();
        if let Some(guard) = self.queue.prepare_read() {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(err))
                    if err.kind() == io::ErrorKind::WouldBlock => {}
                Err(err) => return Err(io::Error::other(err)),
            }
        }
        self.queue
            .dispatch_pending(&mut self.client)
            .map_err(io::Error::other)?;
        Ok(())
    }

    /// Ask for the lock. The display must not be dispatched between this and the
    /// run that is to be locked, nor have got another socket before it: the
    /// event loop serves what was ready first, first.
    pub fn engage(&self) -> io::Result<()> {
        let Some(manager) = &self.client.manager else {
            return Err(io::Error::other("no ext_session_lock_manager_v1"));
        };
        manager.lock(&self.queue.handle(), ());
        self.connection.flush().map_err(io::Error::other)
    }
}

/// Lock the session of the compositor at `socket`, which is running, as a client
/// that then goes away: the session stays locked, and the place is free for a
/// locker. Nothing happens if there is one that holds the lock.
pub(crate) fn take(socket: &Path) -> io::Result<()> {
    let connection =
        Connection::from_socket(UnixStream::connect(socket)?).map_err(io::Error::other)?;
    let mut queue = connection.new_event_queue();
    let mut client = Client::default();
    connection.display().get_registry(&queue.handle(), ());
    queue.roundtrip(&mut client).map_err(io::Error::other)?;
    let Some(manager) = &client.manager else {
        return Err(io::Error::other("no ext_session_lock_manager_v1"));
    };
    manager.lock(&queue.handle(), ());
    queue.roundtrip(&mut client).map_err(io::Error::other)?;
    Ok(())
}

/// A directory that is removed again.
struct PrivateDir(PathBuf);

impl PrivateDir {
    fn create(parent: &Path) -> io::Result<Self> {
        let path = parent.join(format!("boot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_dir_all(&self.0) {
            tracing::warn!(%err, "cannot remove the socket used for locking");
        }
    }
}

/// `XDG_RUNTIME_DIR` pointing elsewhere for as long as this lives.
struct RuntimeDirSwap(Option<std::ffi::OsString>);

impl RuntimeDirSwap {
    fn to(dir: &Path) -> Self {
        let before = std::env::var_os("XDG_RUNTIME_DIR");
        // SAFETY (icedtea unsafe exception (c)): `BootLock::prepare` is called
        // before the process has a second thread, as its doc demands.
        unsafe { std::env::set_var("XDG_RUNTIME_DIR", dir) };
        Self(before)
    }
}

impl Drop for RuntimeDirSwap {
    fn drop(&mut self) {
        // SAFETY (icedtea unsafe exception (c)): as in `to`.
        unsafe {
            match &self.0 {
                Some(dir) => std::env::set_var("XDG_RUNTIME_DIR", dir),
                None => std::env::remove_var("XDG_RUNTIME_DIR"),
            }
        }
    }
}

/// How long a locked session goes without a working lock screen before it says
/// so. The session daemon has a new one up well within that, if there is to be
/// one.
const NOTICE_DELAY: Duration = Duration::from_secs(4);
/// How long the notice stays that the user asked for. Nobody may be there any
/// more, and the next one is not to find it.
const ASKED_FOR: Duration = Duration::from_secs(30);
const MISSING: [&str; 2] = [
    "This session is locked, but its lock screen is not working.",
    "It is being started again. If it does not appear, press Ctrl+Alt+Delete.",
];
const UNLIT: [&str; 2] = [
    "The lock screen waits for a display that is connected and cannot be switched on.",
    "Unplug that display to unlock this session, or press Ctrl+Alt+Delete.",
];
const ASKED: [&str; 4] = [
    "This session is locked. Press Esc to go back to the lock screen.",
    "If the lock screen does not work, press Ctrl+Alt+Delete again to have it replaced.",
    "If that changes nothing, another program started it: only to end that, or to log out, helps then.",
    "To log out, press Ctrl+Alt+Backspace. That closes all apps, and unsaved work is lost.",
];
const NOTICE_COLOR: [u8; 4] = [0xe0, 0xe0, 0xe0, 0xff];
/// How long an output is waited for that has yet to present a frame without the
/// desktop. One that presents nothing at all, like a window that is hidden,
/// would have it never count as locked, and nobody could sleep.
const PRESENT_BUDGET: Duration = Duration::from_secs(2);
/// All of the desktop: every band but that of the lock. None is drawn while the
/// session is locked, so there is nothing to see on an output that no lock
/// surface covers, like one that was just plugged in. `wlr`'s own black fill is
/// only as large as the outputs were when the lock was taken.
const DESKTOP: [wlr::Band; 5] = [
    wlr::Band::Background,
    wlr::Band::Bottom,
    wlr::Band::Toplevel,
    wlr::Band::Top,
    wlr::Band::Overlay,
];

/// The outputs that may still show the desktop, although it is not drawn any
/// more: until they have presented a frame since. Hiding it damages all of them,
/// so each gets one.
///
/// `wlr` 0.20.39 does not pass on when a frame is presented. But it is known: an
/// output asks for its next frame once the one that was committed is on the
/// screen. Replace this when `wlr` tells, by itself or by when it announces the
/// lock.
#[derive(Debug, Default)]
struct Showing {
    outputs: HashMap<wlr::OutputId, bool>,
    until: Option<Instant>,
}

impl Showing {
    fn hidden(&mut self, outputs: impl IntoIterator<Item = wlr::OutputId>, now: Instant) {
        self.outputs = outputs.into_iter().map(|id| (id, false)).collect();
        self.until = Some(now + PRESENT_BUDGET);
    }

    fn committed(&mut self, id: wlr::OutputId) {
        if let Some(committed) = self.outputs.get_mut(&id) {
            *committed = true;
        }
    }

    fn asks_for_frame(&mut self, id: wlr::OutputId) {
        if self.outputs.get(&id) == Some(&true) {
            self.outputs.remove(&id);
        }
    }

    /// Whether any does, and is still waited for.
    fn any(&self, now: Instant) -> bool {
        !self.outputs.is_empty() && self.until.is_some_and(|until| now < until)
    }
}

/// What the user is told over a locked session.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Notice {
    #[default]
    None,
    /// That there is no working lock screen.
    Missing,
    /// That the lock screen waits for an output, see [`LockScreen::unlit`].
    Unlit,
    /// What they can do, because they asked.
    Asked,
}

/// What a key press does to a locked session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LockKey {
    /// It was for the notice.
    Taken,
    LogOut,
    /// It is for the lock screen.
    Pass,
}

/// The compositor's own part of a locked session.
#[derive(Default)]
pub(crate) struct LockScreen {
    /// Whether the desktop is hidden, and where that is yet to be seen.
    hidden: bool,
    showing: Showing,
    /// Whether the bus is yet to be told that the session is locked.
    unreported: bool,
    /// How often the session was locked.
    count: u32,
    record: LockRecord,
    /// Until the running display has seen its request.
    boot: Option<BootLock>,
    /// The next lock is the compositor's own, see [`crate::sleep`]: nobody is
    /// there to show anything on it.
    own: bool,
    /// Whether a locker asked for this lock.
    asked: bool,
    /// The mapped lock surfaces, and what they are for.
    surfaces: HashMap<wlr::SurfaceId, Option<wlr::OutputId>>,
    /// The one that gets the keys: `wlr` 0.20.39 gives them to the first there is,
    /// and to no other when that one goes. Remove this once it does.
    keyboard: Option<wlr::SurfaceId>,
    /// Whether a lock surface was mapped since the last turn of the loop, which is
    /// when `wlr` looks whether to tell the locker of its lock.
    covered_more: bool,
    /// Whether the locker covers every output, and was told that the session is
    /// locked.
    announced: bool,
    /// Whether the lock screen, or its being missing, is known not to change
    /// without another locker.
    broken: bool,
    /// See [`State::wake_outputs`].
    woken: Vec<wlr::OutputId>,
    /// Those that it could not light. `wlr` 0.20.39 does not tell any locker of its
    /// lock while there is one, so no other locker would do better.
    unlit: Vec<wlr::OutputId>,
    timer: Option<(OwnedFd, wlr::SourceId)>,
    /// When it is too long without a working lock screen.
    missing_at: Option<Instant>,
    /// When the notice goes that the user asked for.
    asked_until: Option<Instant>,
    notice: Notice,
    notice_nodes: Vec<wlr::BufferId>,
    notice_backs: Vec<wlr::RectId>,
    /// The outputs that the notice was placed on.
    notice_areas: Vec<Rectangle>,
}

impl LockScreen {
    fn is_shown(&self) -> bool {
        !self.surfaces.is_empty()
    }

    /// Whether there is a lock screen that can be unlocked, as far as that shows.
    fn works(&self) -> bool {
        self.announced && self.is_shown() && !self.broken
    }

    /// Whether this output has the lock surface that the keys go to.
    fn has_keyboard(&self, id: wlr::OutputId) -> bool {
        let surface = self
            .keyboard
            .and_then(|surface| self.surfaces.get(&surface));
        surface == Some(&Some(id))
    }

    pub(crate) fn is_timer(&self, source: wlr::SourceId) -> bool {
        self.timer.as_ref().is_some_and(|(_, id)| *id == source)
    }

    pub(crate) fn count(&self) -> u32 {
        self.count
    }

    /// Whether the lock that was asked for at the start is still not there.
    pub(crate) fn boot_lock_is_missing(&self) -> bool {
        self.boot.is_some()
    }

    /// Have the timer fire at whatever is due next, if anything is.
    fn set_timer(&self) {
        use rustix::time::{Itimerspec, TimerfdTimerFlags, Timespec, timerfd_settime};
        let Some((timer, _)) = &self.timer else {
            return;
        };
        // The lock is reported by then at the latest, also if nothing else happens.
        let report_at = self.showing.until.filter(|_| self.unreported);
        let due = [self.missing_at, self.asked_until, report_at]
            .into_iter()
            .flatten();
        // Zero would disarm it.
        let delay = due.min().map_or(Duration::ZERO, |at| {
            at.saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1))
        });
        let zero = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let spec = Itimerspec {
            it_interval: zero,
            it_value: Timespec {
                tv_sec: delay.as_secs() as _,
                tv_nsec: delay.subsec_nanos() as _,
            },
        };
        if let Err(err) = timerfd_settime(timer, TimerfdTimerFlags::empty(), &spec) {
            tracing::warn!(%err, "cannot set the lock screen's timer");
        }
    }
}

impl State {
    /// Keep `record` up to date from here on. Call this before the run: it
    /// registers an event source.
    pub fn attach_lock_record(&mut self, runtime: &wlr::Runtime, record: LockRecord) {
        use rustix::time::{TimerfdClockId, TimerfdFlags, timerfd_create};
        self.lock_screen.record = record;
        let timer = timerfd_create(
            TimerfdClockId::Monotonic,
            TimerfdFlags::CLOEXEC | TimerfdFlags::NONBLOCK,
        )
        .map_err(io::Error::from)
        .and_then(|timer| Ok((timer.try_clone()?, timer)));
        match timer {
            Ok((timer, source)) => {
                let id = runtime.add_fd(source, wlr::Interest::READABLE);
                self.lock_screen.timer = Some((timer, id));
            }
            Err(err) => tracing::error!(%err, "a lock screen that is missing will not be noticed"),
        }
    }

    /// Come up locked: hide the desktop from the first frame on, and expect the
    /// lock that `boot` asked for.
    pub fn start_locked(&mut self, boot: BootLock) {
        self.session_locked = true;
        self.lock_screen.boot = Some(boot);
        self.enter_lock();
    }

    pub(crate) fn enter_lock(&mut self) {
        // First of all: a crash from here on must not unlock.
        self.lock_screen.record.set(true);
        self.lock_screen.count = self.lock_screen.count.wrapping_add(1);
        if !self.lock_screen.hidden {
            self.lock_screen.hidden = true;
            self.draw_desktop(false);
            let lit = self.output_ids.keys().copied();
            self.lock_screen.showing.hidden(lit, Instant::now());
        }
        self.lock_screen.unreported = true;
        self.lock_screen.announced = false;
        self.lock_screen.broken = false;
        let own = std::mem::take(&mut self.lock_screen.own);
        self.lock_screen.asked = !own && self.lock_screen.boot.is_none();
        // It now asks what outputs there are.
        if self.lock_screen.asked {
            self.wake_outputs();
        }
        self.expect_lock_screen();
    }

    /// Give a lock screen the time to be there and to work.
    fn expect_lock_screen(&mut self) {
        self.lock_screen.missing_at = Some(Instant::now() + NOTICE_DELAY);
        self.lock_screen.set_timer();
    }

    /// Whether the compositor is about to lock the session itself.
    pub(crate) fn expect_own_lock(&mut self, expected: bool) {
        self.lock_screen.own = expected;
    }

    pub(crate) fn leave_lock(&mut self) {
        self.lock_screen.record.set(false);
        self.lock_screen.surfaces.clear();
        self.lock_screen.keyboard = None;
        self.lock_screen.asked = false;
        self.lock_screen.broken = false;
        self.lock_screen.missing_at = None;
        self.set_notice(Notice::None);
        self.lock_screen.hidden = false;
        self.lock_screen.showing.outputs.clear();
        self.lock_screen.unreported = false;
        self.draw_desktop(true);
        self.rest_outputs();
    }

    /// Whether the session is locked and no output shows the desktop any more.
    /// This is what others are told, who may put the machine to sleep on it.
    pub(crate) fn is_locked(&self) -> bool {
        self.session_locked && !self.lock_screen.showing.any(Instant::now())
    }

    /// What the lock screen is doing, for who starts and replaces it. The states
    /// are those of `docs/superpowers/specs/2026-09-19-de-session-vm-design.md`.
    pub(crate) fn lock_screen_state(&self) -> LockScreenState {
        if self.output_ids.is_empty() {
            // There is nothing that it could be on.
            LockScreenState::Shown
        } else if self.lock_screen.broken {
            LockScreenState::Broken
        } else if self.lock_screen.is_shown() {
            LockScreenState::Shown
        } else if self.lock_screen.asked {
            LockScreenState::Blank
        } else {
            LockScreenState::Absent
        }
    }

    pub(crate) fn output_has_committed(&mut self, id: wlr::OutputId) {
        self.lock_screen.showing.committed(id);
    }

    /// Call this before the frame that `id` asks for is committed.
    pub(crate) fn output_asks_for_frame(&mut self, id: wlr::OutputId) {
        self.lock_screen.showing.asks_for_frame(id);
        self.report_lock();
    }

    /// Tell the bus of the lock once it is there to see.
    pub(crate) fn report_lock(&mut self) {
        if !self.lock_screen.unreported {
            return;
        }
        // One that was switched off or unplugged shows nothing.
        let lit = &self.output_ids;
        self.lock_screen
            .showing
            .outputs
            .retain(|id, _| lit.contains_key(id));
        if self.is_locked() {
            if !self.lock_screen.showing.outputs.is_empty() {
                tracing::error!("an output presents nothing; it may still show the desktop");
            }
            self.lock_screen.unreported = false;
            self.tell_of_lock();
        }
    }

    /// Have whoever starts lock screens look at this one.
    fn have_lock_screen_looked_at(&mut self) {
        // The same signal tells of the lock, which has to be there to see first.
        if !self.lock_screen.unreported {
            self.tell_of_lock();
        }
    }

    fn tell_of_lock(&mut self) {
        self.emit(icedtea_contract::Event::SessionLockChanged(true));
        self.emit_pending();
    }

    /// Light the outputs that are off, for the moment until the locker is told
    /// that the session is locked.
    ///
    /// Remove this once `wlr` leaves outputs that are off out of it. 0.20.39
    /// tells the locker when it covers every output, and counts those, which it
    /// cannot cover. A locker that is not told does not let the user unlock.
    ///
    /// The model of the desktop does not learn of it: to that they stay off, and
    /// no window or setting moves.
    fn wake_outputs(&mut self) {
        let Some(rt) = self.wayland.runtime().cloned() else {
            return;
        };
        self.lock_screen.unlit.clear();
        for (&id, off) in &self.off_outputs {
            let woken = rt
                .output(id)
                .map(|output| self.light_output(&rt, &output, &off.name));
            match woken {
                Some(Ok(_)) if !self.lock_screen.woken.contains(&id) => {
                    self.lock_screen.woken.push(id);
                }
                Some(Err(err)) => {
                    tracing::error!(%err, name = %off.name, "cannot light an output for the locker");
                    self.lock_screen.unlit.push(id);
                }
                _ => {}
            }
        }
    }

    /// Undo [`Self::wake_outputs`], but for what was switched on since, and for
    /// the output whose lock surface has the keyboard: no other would get it.
    fn rest_outputs(&mut self) {
        let Some(rt) = self.wayland.runtime().cloned() else {
            return;
        };
        let (keep, rest) = std::mem::take(&mut self.lock_screen.woken)
            .into_iter()
            .partition(|id| self.lock_screen.has_keyboard(*id));
        self.lock_screen.woken = keep;
        let mut is_changed = false;
        for id in rest {
            if !self.off_outputs.contains_key(&id) {
                continue;
            }
            match rt.output(id).map(|output| output.disable()) {
                Some(Ok(())) => is_changed = true,
                Some(Err(err)) => tracing::error!(%err, "cannot switch an output off again"),
                None => {}
            }
        }
        // It may have been told of as on meanwhile, for something else.
        if is_changed {
            rt.update_output_manager_state();
        }
    }

    /// Whether a lock surface is on every output but for those in `except`.
    fn is_covered(&self, except: &[wlr::OutputId]) -> bool {
        let mut outputs = self.output_ids.keys().chain(self.off_outputs.keys());
        outputs.all(|id| {
            let mut surfaces = self.lock_screen.surfaces.values();
            except.contains(id) || surfaces.any(|output| output.as_ref() == Some(id))
        })
    }

    /// Whether the lock screen would work, were it not for an output that cannot be
    /// lit.
    ///
    /// Remove this with [`Self::wake_outputs`].
    fn waits_for_unlit(&self) -> bool {
        self.lock_screen.is_shown() && self.is_covered(&self.lock_screen.unlit)
    }

    /// An output was unplugged. It may be the one that the locker waits for: `wlr`
    /// looks again at the next thing that the locker draws.
    pub(crate) fn lock_output_gone(&mut self) {
        self.lock_screen.covered_more |= self.session_locked && self.lock_screen.is_shown();
    }

    /// Take in what the last turn of the loop did to the lock screen.
    ///
    /// A `wlr` that announces the lock without waiting for its surfaces has done
    /// so by the time that this finds them, and needs no [`Self::wake_outputs`].
    pub(crate) fn settle_lock_screen(&mut self) {
        self.report_lock();
        if !self.session_locked {
            return;
        }
        let screen = &self.lock_screen;
        let has_keyboard = screen
            .keyboard
            .is_some_and(|id| screen.surfaces.contains_key(&id));
        if screen.is_shown() && !has_keyboard && !screen.broken {
            tracing::error!("the lock screen lost the keyboard with its output");
            self.break_lock_screen();
        }
        let covered_more = std::mem::take(&mut self.lock_screen.covered_more);
        if covered_more && !self.lock_screen.announced {
            // Not with one that could not be lit, see `waits_for_unlit`.
            if self.is_covered(&[]) {
                // The last one to be mapped made `wlr` tell the locker.
                self.lock_screen.announced = true;
                self.rest_outputs();
            } else {
                // It is getting there.
                self.expect_lock_screen();
            }
        }
        if covered_more && self.lock_screen.works() {
            self.lock_screen.missing_at = None;
            self.lock_screen.set_timer();
            if matches!(self.lock_screen.notice, Notice::Missing | Notice::Unlit) {
                self.set_notice(Notice::None);
            }
        }
    }

    /// The lock screen is of no use, and only another locker changes that.
    fn break_lock_screen(&mut self) {
        self.lock_screen.broken = true;
        self.expect_lock_screen();
        self.have_lock_screen_looked_at();
    }

    fn draw_desktop(&self, drawn: bool) {
        let Some(rt) = self.wayland.runtime() else {
            return;
        };
        for band in DESKTOP {
            let done = rt
                .band_node(band)
                .and_then(|node| rt.set_node_enabled(node, drawn));
            if done.is_none() {
                tracing::error!(?band, drawn, "cannot show or hide a part of the desktop");
            }
        }
    }

    /// The lock that was asked for at the start is there.
    pub(crate) fn boot_lock_arrived(&mut self) {
        // Closes its connection, which leaves the session locked.
        if self.lock_screen.boot.take().is_some() {
            tracing::info!("the session was locked before the last compositor ended, and still is");
        }
    }

    pub(crate) fn lock_surface_mapped(&mut self, id: wlr::SurfaceId) {
        if !self.session_locked {
            return;
        }
        let Some(rt) = self.wayland.runtime().cloned() else {
            return;
        };
        if let Some(surface) = rt.lock_surface(id) {
            let output = surface.output().map(|output| output.id());
            if !self.lock_screen.is_shown() {
                self.lock_screen.keyboard = Some(id);
            }
            self.lock_screen.surfaces.insert(id, output);
            self.lock_screen.covered_more = true;
            // The compositor makes no surface, so a locker was first where that was
            // about to lock.
            if !self.lock_screen.asked && !self.lock_screen.announced {
                self.lock_screen.asked = true;
                self.wake_outputs();
            }
            // It came out on top.
            self.remove_notice_nodes();
            self.place_lock_notice();
        }
    }

    pub(crate) fn lock_surface_gone(&mut self, id: wlr::SurfaceId) {
        let known = self.lock_screen.surfaces.remove(&id).is_some();
        if known && !self.lock_screen.is_shown() && self.session_locked {
            // The locker went, or every output did.
            self.lock_screen.keyboard = None;
            self.lock_screen.asked = false;
            self.lock_screen.broken = false;
            self.rest_outputs();
            self.expect_lock_screen();
        }
    }

    /// Take a key press while the session is locked. Whatever the lock screen is
    /// thought to be doing, the user gets to the notice, and from there out.
    pub(crate) fn lock_key(&mut self, mods: crate::input::Modifiers, keysym: u32) -> LockKey {
        use crate::input::{Modifiers, key_name_to_keysym};
        use xkbcommon::xkb::keysyms::{
            KEY_Hyper_R, KEY_ISO_Level3_Shift, KEY_Shift_L, KEY_Terminate_Server,
        };
        let is_chord = mods.contains(Modifiers::CTRL | Modifiers::ALT);
        let asked = self.lock_screen.notice == Notice::Asked;
        if is_chord && keysym == key_name_to_keysym("KEY_Delete") {
            if asked {
                tracing::warn!("the user has the lock screen replaced");
                self.break_lock_screen();
                self.set_notice(Notice::Missing);
            } else {
                self.set_notice(Notice::Asked);
            }
            return LockKey::Taken;
        }
        if !asked {
            return LockKey::Pass;
        }
        let is_backspace = keysym == key_name_to_keysym("KEY_BackSpace");
        if is_chord && (is_backspace || keysym == KEY_Terminate_Server) {
            tracing::info!("logging out of a locked session");
            return LockKey::LogOut;
        }
        let is_modifier =
            (KEY_Shift_L..=KEY_Hyper_R).contains(&keysym) || keysym == KEY_ISO_Level3_Shift;
        if !is_modifier {
            self.dismiss_notice();
        }
        LockKey::Pass
    }

    fn dismiss_notice(&mut self) {
        self.set_notice(self.standing_notice());
    }

    /// What there is to say of the lock screen as it is.
    fn standing_notice(&self) -> Notice {
        if self.lock_screen.works() {
            Notice::None
        } else if !self.lock_screen.broken && self.waits_for_unlit() {
            Notice::Unlit
        } else {
            Notice::Missing
        }
    }

    /// Something was to have happened by now.
    pub(crate) fn lock_timer_fired(&mut self) {
        self.report_lock();
        let now = Instant::now();
        let is_due = |at: Option<Instant>| at.is_some_and(|at| at <= now);
        if is_due(self.lock_screen.asked_until) {
            self.dismiss_notice();
        }
        if is_due(self.lock_screen.missing_at) {
            self.lock_screen.missing_at = None;
            self.miss_lock_screen();
        }
        self.lock_screen.set_timer();
    }

    /// There has been no working lock screen for a while. Say so.
    fn miss_lock_screen(&mut self) {
        if !self.session_locked || self.lock_screen.works() {
            return;
        }
        if self.output_ids.is_empty() {
            // Nobody sees it. There may be one by the time that somebody does.
            self.expect_lock_screen();
            return;
        }
        tracing::error!("the session is locked, and no lock screen is working");
        // Its locker waits for ever to be told of its lock. If that is for an output
        // that cannot be lit, so would any other.
        if self.lock_screen.is_shown() && !self.lock_screen.broken && !self.waits_for_unlit() {
            self.lock_screen.broken = true;
            self.have_lock_screen_looked_at();
        }
        self.rest_outputs();
        if self.lock_screen.notice != Notice::Asked {
            self.set_notice(self.standing_notice());
        }
    }

    fn set_notice(&mut self, notice: Notice) {
        let asked = notice == Notice::Asked;
        self.lock_screen.asked_until = asked.then(|| Instant::now() + ASKED_FOR);
        self.lock_screen.set_timer();
        if self.lock_screen.notice != notice {
            self.lock_screen.notice = notice;
            self.remove_notice_nodes();
            self.place_lock_notice();
        }
    }

    /// Put the notice, if there is one, in the middle of every output there is
    /// now. Call this when they changed.
    pub(crate) fn place_lock_notice(&mut self) {
        let text: &[&str] = match self.lock_screen.notice {
            Notice::None => return,
            Notice::Missing => &MISSING,
            Notice::Unlit => &UNLIT,
            Notice::Asked => &ASKED,
        };
        let areas: Vec<Rectangle> = self.outputs.values().map(|o| o.geometry).collect();
        if areas == self.lock_screen.notice_areas {
            return;
        }
        self.remove_notice_nodes();
        self.lock_screen.notice_areas.clone_from(&areas);
        let Some(rt) = self.wayland.runtime().cloned() else {
            return;
        };
        self.fonts.get_or_init(|| {
            (
                cosmic_text::FontSystem::new(),
                cosmic_text::SwashCache::new(),
            )
        });
        let Some((fonts, swash)) = self.fonts.get_mut() else {
            return;
        };
        let height = crate::ime_overlay::OVERLAY_HEIGHT;
        let lines: Vec<(i32, Vec<u8>)> = text
            .iter()
            .filter_map(|text| {
                // The last glyph may reach a little past its advance.
                let width = crate::ime_overlay::measure_preedit(fonts, text, 0).width + 2;
                let pixels = crate::text::rasterize_title(
                    fonts,
                    swash,
                    text,
                    width,
                    height,
                    0,
                    NOTICE_COLOR,
                )?;
                Some((width, pixels))
            })
            .collect();
        let widest = lines.iter().map(|(width, _)| *width).max().unwrap_or(0);
        let tallest = height * lines.len() as i32;
        for area in &areas {
            let left = |width: i32| area.x + (area.width - width) / 2;
            let top = area.y + (area.height - tallest) / 2;
            // To be read on whatever the lock screen shows.
            let (width, tall) = (widest + 2 * height, tallest + 2 * height);
            match rt.add_rect_in_band(wlr::Band::Lock, width, tall, [0.0, 0.0, 0.0, 1.0]) {
                Ok(back) => {
                    rt.set_rect_position(back, left(width), top - height);
                    self.lock_screen.notice_backs.push(back);
                }
                Err(err) => tracing::warn!(%err, "no background for the lock notice"),
            }
            for ((width, pixels), line) in lines.iter().zip(0..) {
                let Some(node) = rt.add_buffer_in_band(wlr::Band::Lock, *width, height, pixels)
                else {
                    continue;
                };
                rt.set_buffer_position(node, left(*width), top + line * height);
                self.lock_screen.notice_nodes.push(node);
            }
        }
    }

    fn remove_notice_nodes(&mut self) {
        self.lock_screen.notice_areas.clear();
        let nodes = std::mem::take(&mut self.lock_screen.notice_nodes);
        let backs = std::mem::take(&mut self.lock_screen.notice_backs);
        if let Some(rt) = self.wayland.runtime() {
            for node in nodes {
                rt.remove_buffer(node);
            }
            for back in backs {
                rt.remove_rect(back);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reopened(dir: &Path) -> bool {
        LockRecord::open(Some(dir)).expect("the record").1
    }

    /// A frame that was asked for before the lock says nothing of what is on the
    /// screen now.
    #[test]
    fn an_output_shows_the_desktop_until_it_asks_for_the_frame_after_the_next() {
        let id = wlr::OutputId::dangling_for_test();
        let mut showing = Showing::default();
        let now = Instant::now();
        showing.hidden([id], now);
        showing.asks_for_frame(id);
        assert!(showing.any(now), "nothing was committed");
        showing.committed(id);
        assert!(showing.any(now), "nothing was presented");
        showing.asks_for_frame(id);
        assert!(!showing.any(now));
    }

    #[test]
    fn a_lock_screen_works_once_the_output_is_unplugged_that_could_not_be_lit() {
        use wlr::OutputHandler as _;
        let (events, _received) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), events);
        let (output, surface) = (
            wlr::OutputId::dangling_for_test(),
            wlr::SurfaceId::dangling_for_test(),
        );
        let off = crate::state::OffOutput {
            name: "DP-1".to_string(),
            why: crate::state::OffReason::Failed,
        };
        state.off_outputs.insert(output, off);
        state.session_locked = true;
        state.lock_screen.unlit.push(output);
        state.lock_screen.surfaces.insert(surface, None);
        state.lock_screen.keyboard = Some(surface);
        state.lock_screen.covered_more = true;
        state.settle_lock_screen();
        assert!(!state.lock_screen.works());
        assert_eq!(state.standing_notice(), Notice::Unlit);
        state.destroyed(output);
        state.settle_lock_screen();
        assert!(state.lock_screen.works());
        assert_eq!(state.standing_notice(), Notice::None);
    }

    #[test]
    fn an_output_that_is_plugged_in_while_locked_shows_the_notice() {
        let lock = |state: &mut State| {
            state.session_locked = true;
            state.enter_lock();
            state.set_notice(Notice::Missing);
            assert!(state.lock_screen.notice_backs.is_empty(), "control");
        };
        crate::state::with_headless_outputs(2, lock, |state, _| {
            assert_eq!(state.lock_screen.notice_backs.len(), 2);
        });
    }

    /// With nothing else going on, nobody would look again.
    #[test]
    fn the_lock_is_reported_in_time_with_an_output_that_presents_nothing() {
        crate::state::with_headless_outputs(
            1,
            |_| {},
            |state, runtime| {
                state.attach_lock_record(runtime, LockRecord::default());
                state.session_locked = true;
                state.enter_lock();
                assert!(state.lock_screen.unreported, "control");
                // As with a lock screen that works.
                state.lock_screen.missing_at = None;
                state.lock_screen.set_timer();
                let fires_in = |state: &State| {
                    let (timer, _) = state.lock_screen.timer.as_ref().expect("a timer");
                    let left = rustix::time::timerfd_gettime(timer).expect("gettime");
                    Duration::new(left.it_value.tv_sec as u64, left.it_value.tv_nsec as u32)
                };
                assert!(!fires_in(state).is_zero(), "it is not set");
                assert!(fires_in(state) <= PRESENT_BUDGET);
                state.lock_screen.showing.until = Some(Instant::now());
                state.lock_timer_fired();
                assert!(!state.lock_screen.unreported);
                assert!(fires_in(state).is_zero(), "it goes on");
            },
        );
    }

    /// A lock screen that breaks is told of by the signal that tells of the lock.
    #[test]
    fn a_lock_that_is_not_there_to_see_is_not_told_of_when_its_screen_breaks() {
        let (tx, events) = crossbeam_channel::unbounded();
        crate::state::with_headless_outputs(
            1,
            |state| state.dbus_tx = tx,
            move |state, _| {
                let told = || {
                    let events = events.try_iter();
                    events
                        .filter(|e| e.event == icedtea_contract::Event::SessionLockChanged(true))
                        .count()
                };
                state.session_locked = true;
                state.enter_lock();
                state.break_lock_screen();
                assert!(!state.is_locked(), "control");
                assert_eq!(told(), 0);
                state.lock_screen.showing.until = Some(Instant::now());
                let (reply, is_locked) = crossbeam_channel::bounded(1);
                state.handle_command(crate::dbus::DbCommand::SessionLocked { reply });
                assert_eq!(is_locked.try_recv(), Ok(true));
                assert_eq!(told(), 1, "who asked knows of it already");
                state.break_lock_screen();
                assert_eq!(told(), 1, "and now it is looked at at once");
            },
        );
    }

    /// As one whose window is hidden, or whose commits are refused.
    #[test]
    fn an_output_that_presents_nothing_is_not_waited_for_for_ever() {
        let mut showing = Showing::default();
        let now = Instant::now();
        showing.hidden([wlr::OutputId::dangling_for_test()], now);
        assert!(showing.any(now + PRESENT_BUDGET - Duration::from_millis(1)));
        assert!(!showing.any(now + PRESENT_BUDGET));
    }

    #[test]
    fn a_new_session_is_not_locked() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(!reopened(dir.path()));
        assert!(!reopened(dir.path()), "nor after a crash without a lock");
        let (_, locked) = LockRecord::open(None).expect("none is needed");
        assert!(!locked, "nor without a unit");
    }

    #[test]
    fn the_record_follows_the_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut record, _) = LockRecord::open(Some(dir.path())).expect("the record");
        record.set(true);
        assert!(reopened(dir.path()));
        assert!(reopened(dir.path()), "looking at it does not unlock");
        record.set(false);
        assert!(!reopened(dir.path()));
    }

    #[test]
    fn a_record_that_cannot_be_understood_means_locked() {
        for content in [&b""[..], b"unlocke", b"unlocked\n", b"\xff\0"] {
            let dir = tempfile::tempdir().expect("tempdir");
            std::fs::write(dir.path().join(RECORD), content).expect("write");
            assert!(reopened(dir.path()), "{content:?}");
            assert!(reopened(dir.path()), "{content:?}, after another crash");
        }
    }

    #[test]
    fn without_a_record_where_there_is_to_be_one_there_is_no_compositor() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join(RECORD)).expect("mkdir");
        assert!(LockRecord::open(Some(dir.path())).is_err());
        assert!(LockRecord::open(Some(&dir.path().join("gone"))).is_err());
    }

    #[test]
    fn a_record_that_was_removed_is_made_again() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut record, _) = LockRecord::open(Some(dir.path())).expect("the record");
        std::fs::remove_file(dir.path().join(RECORD)).expect("remove");
        record.set(true);
        assert!(reopened(dir.path()));
        std::fs::remove_file(dir.path().join(RECORD)).expect("remove");
        record.set(false);
        assert!(!reopened(dir.path()), "it says so, and is not just there");
    }

    #[test]
    fn only_the_user_can_read_the_record() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        LockRecord::open(Some(dir.path())).expect("the record");
        let mode = std::fs::metadata(dir.path().join(RECORD))
            .expect("record")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
