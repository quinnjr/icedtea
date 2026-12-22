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

use icedtea_contract::Rectangle;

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
    file: Option<File>,
}

impl LockRecord {
    /// Open the record in `dir`, and tell whether the session was left locked.
    /// Only a record that says it was not, or none at all, means that it was
    /// not. Without a `dir` nothing restarts this compositor, and there is
    /// nothing to record.
    pub fn open(dir: Option<&Path>) -> (Self, bool) {
        let Some(dir) = dir else {
            return (Self::default(), false);
        };
        let path = dir.join(RECORD);
        let locked = match std::fs::read(&path) {
            Ok(content) => content != UNLOCKED,
            Err(err) => err.kind() != io::ErrorKind::NotFound,
        };
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path);
        let record = match file {
            Ok(file) => Self { file: Some(file) },
            Err(err) => {
                tracing::error!(%err, path = %path.display(), "cannot record whether the session is locked");
                Self::default()
            }
        };
        record.set(locked);
        (record, locked)
    }

    /// Record that the session is locked, or no longer is.
    pub fn set(&self, locked: bool) {
        let Some(file) = &self.file else {
            return;
        };
        let state = if locked { LOCKED } else { UNLOCKED };
        let written = file
            .write_all_at(state, 0)
            .and_then(|()| file.set_len(state.len() as u64));
        if let Err(err) = written {
            tracing::error!(%err, locked, "cannot record whether the session is locked");
        }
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
    /// second thread: libwayland takes the directory of a socket from the
    /// environment.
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

/// How long a locked session goes without a lock screen before it says so. The
/// session daemon has a new one up well within that, if there is to be one.
const NOTICE_DELAY: Duration = Duration::from_secs(4);
const NOTICE: [&str; 3] = [
    "This session is locked, but its lock screen is not working.",
    "It is being started again. If it does not appear, press Ctrl+Alt+Delete to log out.",
    "Logging out closes all apps. Unsaved work is lost.",
];
const NOTICE_COLOR: [u8; 4] = [0xe0, 0xe0, 0xe0, 0xff];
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
struct Showing(HashMap<wlr::OutputId, bool>);

impl Showing {
    fn hidden(&mut self, outputs: impl IntoIterator<Item = wlr::OutputId>) {
        self.0 = outputs.into_iter().map(|id| (id, false)).collect();
    }

    fn committed(&mut self, id: wlr::OutputId) {
        if let Some(committed) = self.0.get_mut(&id) {
            *committed = true;
        }
    }

    fn asks_for_frame(&mut self, id: wlr::OutputId) {
        if self.0.get(&id) == Some(&true) {
            self.0.remove(&id);
        }
    }
}

/// The compositor's own part of a locked session.
#[derive(Default)]
pub(crate) struct LockScreen {
    /// Whether the desktop is hidden, and where that is yet to be seen.
    hidden: bool,
    showing: Showing,
    /// Whether the bus is yet to be told that the session is locked.
    unreported: bool,
    record: LockRecord,
    /// Until the running display has seen its request.
    boot: Option<BootLock>,
    /// The mapped lock surfaces, and what they are for.
    surfaces: HashMap<wlr::SurfaceId, Option<wlr::OutputId>>,
    /// Whether the locker covers every output, and was told that the session is
    /// locked.
    announced: bool,
    /// See [`State::wake_outputs`].
    woken: Vec<wlr::OutputId>,
    /// Fires when there has been no working lock screen for [`NOTICE_DELAY`].
    timer: Option<(OwnedFd, wlr::SourceId)>,
    /// Whether the user is told that there is no lock screen, and can log out.
    notice: bool,
    notice_nodes: Vec<wlr::BufferId>,
    /// The outputs that `notice_nodes` were placed on.
    notice_areas: Vec<Rectangle>,
}

impl LockScreen {
    pub(crate) fn is_shown(&self) -> bool {
        !self.surfaces.is_empty()
    }

    /// Whether there is a lock screen that can be unlocked, as far as that shows.
    fn works(&self) -> bool {
        self.announced && self.is_shown()
    }

    pub(crate) fn is_timer(&self, source: wlr::SourceId) -> bool {
        self.timer.as_ref().is_some_and(|(_, id)| *id == source)
    }

    /// Whether the lock that was asked for at the start is still not there.
    pub(crate) fn boot_lock_is_missing(&self) -> bool {
        self.boot.is_some()
    }

    fn set_timer(&self, delay: Duration) {
        use rustix::time::{Itimerspec, TimerfdTimerFlags, Timespec, timerfd_settime};
        let Some((timer, _)) = &self.timer else {
            return;
        };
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
        if !self.lock_screen.hidden {
            self.lock_screen.hidden = true;
            self.draw_desktop(false);
            let lit = self.output_ids.keys().copied();
            self.lock_screen.showing.hidden(lit);
        }
        self.lock_screen.unreported = true;
        self.lock_screen.announced = false;
        // That is the lock of a client, which now asks what outputs there are.
        if self.lock_screen.boot.is_none() {
            self.wake_outputs();
        }
        self.lock_screen.set_timer(NOTICE_DELAY);
    }

    pub(crate) fn leave_lock(&mut self) {
        self.lock_screen.record.set(false);
        self.lock_screen.surfaces.clear();
        self.hide_lock_notice();
        self.lock_screen.hidden = false;
        self.lock_screen.showing.0.clear();
        self.lock_screen.unreported = false;
        self.draw_desktop(true);
        self.rest_outputs();
    }

    /// Whether the session is locked and no output shows the desktop any more.
    /// This is what others are told, who may put the machine to sleep on it.
    pub(crate) fn is_locked(&self) -> bool {
        self.session_locked && self.lock_screen.showing.0.is_empty()
    }

    /// Whether there is a lock screen, or no output that it could be on.
    pub(crate) fn has_lock_screen(&self) -> bool {
        self.lock_screen.is_shown() || self.output_ids.is_empty()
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
            .0
            .retain(|id, _| lit.contains_key(id));
        if self.is_locked() {
            self.lock_screen.unreported = false;
            self.emit(icedtea_contract::Event::SessionLockChanged(true));
            self.emit_pending();
        }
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
        for &id in self.disabled_outputs.keys() {
            let woken = rt.output(id).map(|out| out.enable_with_preferred_mode());
            match woken {
                Some(Ok(())) if !self.lock_screen.woken.contains(&id) => {
                    self.lock_screen.woken.push(id);
                }
                Some(Err(err)) => tracing::error!(%err, "cannot light an output for the locker"),
                _ => {}
            }
        }
    }

    /// Undo [`Self::wake_outputs`], but for what was switched on since. Being off
    /// has no mode, and scale and position were not touched.
    fn rest_outputs(&mut self) {
        let Some(rt) = self.wayland.runtime().cloned() else {
            return;
        };
        for id in std::mem::take(&mut self.lock_screen.woken) {
            if self.disabled_outputs.contains_key(&id)
                && let Some(Err(err)) = rt.output(id).map(|output| output.disable())
            {
                tracing::error!(%err, "cannot switch an output off again");
            }
        }
    }

    /// Take in what the last turn of the loop did to the lock screen.
    ///
    /// A `wlr` that announces the lock without waiting for its surfaces has done
    /// so by the time that this finds them, and needs no [`Self::wake_outputs`].
    pub(crate) fn settle_lock_screen(&mut self) {
        self.report_lock();
        if !self.session_locked || self.lock_screen.announced {
            return;
        }
        let covered = |id: &wlr::OutputId| {
            let mut surfaces = self.lock_screen.surfaces.values();
            surfaces.any(|output| output.as_ref() == Some(id))
        };
        let mut lit = self.output_ids.keys().chain(&self.lock_screen.woken);
        if self.lock_screen.is_shown() && lit.all(covered) {
            // The commit that completed it made `wlr` tell the locker.
            self.lock_screen.announced = true;
            self.hide_lock_notice();
            self.rest_outputs();
        }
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
            self.lock_screen.surfaces.insert(id, output);
            if self.lock_screen.announced {
                self.hide_lock_notice();
            }
        }
    }

    pub(crate) fn lock_surface_gone(&mut self, id: wlr::SurfaceId) {
        let known = self.lock_screen.surfaces.remove(&id).is_some();
        if known && !self.lock_screen.is_shown() && self.session_locked {
            self.rest_outputs();
            self.lock_screen.set_timer(NOTICE_DELAY);
        }
    }

    /// Whether this key press logs out of a session that is locked and has no
    /// lock screen to unlock it.
    pub(crate) fn logs_out_of_lock(&self, mods: crate::input::Modifiers, keysym: u32) -> bool {
        use crate::input::{Modifiers, key_name_to_keysym};
        self.session_locked
            && self.lock_screen.notice
            && mods.contains(Modifiers::CTRL | Modifiers::ALT)
            && keysym == key_name_to_keysym("KEY_Delete")
    }

    /// There has been no lock screen for a while. Say so.
    pub(crate) fn show_lock_notice(&mut self) {
        if !self.session_locked || self.lock_screen.works() {
            return;
        }
        self.rest_outputs();
        if self.lock_screen.notice {
            return;
        }
        tracing::error!("the session is locked, and no lock screen is working");
        self.lock_screen.notice = true;
        self.place_lock_notice();
    }

    /// Put the notice, if there is one, in the middle of every output there is
    /// now. Call this when they changed.
    pub(crate) fn place_lock_notice(&mut self) {
        if !self.lock_screen.notice {
            return;
        }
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
        for (line, text) in (0..).zip(NOTICE) {
            // The last glyph may reach a little past its advance.
            let width = crate::ime_overlay::measure_preedit(fonts, text, 0).width + 2;
            let Some(pixels) =
                crate::text::rasterize_title(fonts, swash, text, width, height, 0, NOTICE_COLOR)
            else {
                continue;
            };
            for area in &areas {
                let Some(node) = rt.add_buffer_in_band(wlr::Band::Lock, width, height, &pixels)
                else {
                    continue;
                };
                rt.set_buffer_position(
                    node,
                    area.x + (area.width - width) / 2,
                    area.y + area.height / 2 + (line - 1) * height,
                );
                self.lock_screen.notice_nodes.push(node);
            }
        }
    }

    fn hide_lock_notice(&mut self) {
        self.lock_screen.set_timer(Duration::ZERO);
        self.lock_screen.notice = false;
        self.remove_notice_nodes();
    }

    fn remove_notice_nodes(&mut self) {
        self.lock_screen.notice_areas.clear();
        let nodes = std::mem::take(&mut self.lock_screen.notice_nodes);
        if let Some(rt) = self.wayland.runtime() {
            for node in nodes {
                rt.remove_buffer(node);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reopened(dir: &Path) -> bool {
        LockRecord::open(Some(dir)).1
    }

    /// A frame that was asked for before the lock says nothing of what is on the
    /// screen now.
    #[test]
    fn an_output_shows_the_desktop_until_it_asks_for_the_frame_after_the_next() {
        let id = wlr::OutputId::dangling_for_test();
        let mut showing = Showing::default();
        showing.hidden([id]);
        showing.asks_for_frame(id);
        assert!(!showing.0.is_empty(), "nothing was committed");
        showing.committed(id);
        assert!(!showing.0.is_empty(), "nothing was presented");
        showing.asks_for_frame(id);
        assert!(showing.0.is_empty());
    }

    #[test]
    fn a_new_session_is_not_locked() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(!reopened(dir.path()));
        assert!(!reopened(dir.path()), "nor after a crash without a lock");
        assert!(!LockRecord::open(None).1, "nor without a unit");
    }

    #[test]
    fn the_record_follows_the_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (record, _) = LockRecord::open(Some(dir.path()));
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
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join(RECORD)).expect("mkdir");
        assert!(reopened(dir.path()), "not even a file");
    }

    #[test]
    fn only_the_user_can_read_the_record() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let _record = LockRecord::open(Some(dir.path()));
        let mode = std::fs::metadata(dir.path().join(RECORD))
            .expect("record")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
