//! What keeps a locked session locked when a process goes away.
//!
//! `wlr` covers the locker: one that dies leaves the session locked. The
//! compositor itself is covered here. A [`LockRecord`] outlives a crash, and a
//! compositor that finds the session was locked takes the lock again, with a
//! [`BootLock`], before any client is served.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Read as _};
use std::os::fd::{AsFd as _, OwnedFd};
use std::os::unix::fs::{DirBuilderExt as _, FileExt as _, OpenOptionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use wayland_client::protocol::wl_registry;
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
use wayland_protocols::ext::session_lock::v1::client::{
    ext_session_lock_manager_v1::ExtSessionLockManagerV1, ext_session_lock_v1::ExtSessionLockV1,
};
use wayland_protocols::wp::security_context::v1::client::{
    wp_security_context_manager_v1::WpSecurityContextManagerV1,
    wp_security_context_v1::WpSecurityContextV1,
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
    contexts: Option<WpSecurityContextManagerV1>,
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
        {
            match interface.as_str() {
                "ext_session_lock_manager_v1" => {
                    client.manager = Some(registry.bind(name, 1, queue, ()));
                }
                "wp_security_context_manager_v1" => {
                    client.contexts = Some(registry.bind(name, 1, queue, ()));
                }
                _ => {}
            }
        }
    }
}

delegate_noop!(Client: ExtSessionLockManagerV1);
delegate_noop!(Client: ignore ExtSessionLockV1);
delegate_noop!(Client: WpSecurityContextManagerV1);
delegate_noop!(Client: WpSecurityContextV1);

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

/// Another socket of a running compositor, which knows each client that connects
/// through it by a security context. Closed when this is dropped; who is connected
/// by then stays so.
#[derive(Debug)]
pub struct ContextSocket {
    path: PathBuf,
    /// The compositor listens for as long as this is open.
    _open: UnixStream,
}

impl ContextSocket {
    /// Have the compositor at `socket` listen at `path` as well.
    ///
    /// # Errors
    ///
    /// When it has no such protocol, or refuses, as it does from within a context.
    pub fn open(socket: &Path, path: PathBuf, engine: &str, instance: &str) -> io::Result<Self> {
        let connection =
            Connection::from_socket(UnixStream::connect(socket)?).map_err(io::Error::other)?;
        let mut queue = connection.new_event_queue();
        let mut client = Client::default();
        connection.display().get_registry(&queue.handle(), ());
        queue.roundtrip(&mut client).map_err(io::Error::other)?;
        let Some(contexts) = &client.contexts else {
            return Err(io::Error::other("no wp_security_context_manager_v1"));
        };
        // Of a compositor that had this name before and crashed.
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        let (theirs, open) = UnixStream::pair()?;
        // From here on the file is removed again.
        let opened = Self { path, _open: open };
        let context =
            contexts.create_listener(listener.as_fd(), theirs.as_fd(), &queue.handle(), ());
        context.set_sandbox_engine(engine.to_string());
        context.set_instance_id(instance.to_string());
        context.commit();
        queue.roundtrip(&mut client).map_err(io::Error::other)?;
        Ok(opened)
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ContextSocket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

const ENGINE: &str = "org.icedtea.Compositor";

/// By what this process knows its own context from one that somebody else made:
/// anyone can claim any name in theirs, but nobody can guess this.
fn secret() -> io::Result<&'static str> {
    static SECRET: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    if SECRET.get().is_none() {
        let mut bytes = [0; 16];
        File::open("/dev/urandom")?.read_exact(&mut bytes)?;
        let _ = SECRET.set(format!("{:032x}", u128::from_ne_bytes(bytes)));
    }
    SECRET
        .get()
        .map(String::as_str)
        .ok_or_else(|| io::Error::other("no secret"))
}

/// Open the socket for the lockers of the session daemon, next to the one at
/// `socket`. See "Who may lock" in
/// `docs/superpowers/specs/2026-09-19-de-session-vm-design.md`.
pub(crate) fn open_locker_socket(socket: &Path) -> io::Result<ContextSocket> {
    let name = socket.file_name().unwrap_or_default().to_string_lossy();
    let path = socket.with_file_name(format!("icedtea-locker-{name}"));
    ContextSocket::open(socket, path, ENGINE, secret()?)
}

/// What the compositor knows of a client that wants to lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Asker {
    /// This process, or a locker on the socket that it opened for those.
    Ours,
    /// An app in a sandbox.
    Sandboxed,
    /// Any other program.
    Other,
}

impl Asker {
    pub(crate) fn of(request: &wlr::SessionLockRequest) -> Self {
        let context = request.security_context();
        Self::new(
            request.pid(),
            context.map(|context| (context.sandbox_engine(), context.instance_id())),
        )
    }

    /// By the process that connected it, and the engine and the instance of its
    /// security context.
    fn new(pid: Option<u32>, context: Option<(Option<&str>, Option<&str>)>) -> Self {
        match context {
            Some((engine, instance)) => {
                let secret = secret().ok();
                if engine == Some(ENGINE) && secret.is_some() && instance == secret {
                    Self::Ours
                } else {
                    Self::Sandboxed
                }
            }
            None if pid == Some(std::process::id()) => Self::Ours,
            None => Self::Other,
        }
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
/// Instead, if the setting that names the locker is damaged: none is started then.
const DAMAGED: [&str; 4] = [
    "This session is locked, but there is no lock screen, as the lock command that is set is damaged.",
    "To get out, press Ctrl+Alt+Delete and then Ctrl+Alt+Backspace. That logs you out and closes all apps.",
    "Then run “registry unset /org/icedtea/power/locker_command”, and set the lock command again.",
    "To keep unsaved work, do so from another computer instead: the lock screen appears once it is set.",
];
const ASKED: [&str; 4] = [
    "This session is locked. Press Esc to go back to the lock screen.",
    "If the lock screen does not work, press Ctrl+Alt+Delete again to have it replaced.",
    "If that changes nothing, another program started it: only to end that, or to log out, helps then.",
    "To log out, press Ctrl+Alt+Backspace. That closes all apps, and unsaved work is lost.",
];
/// What follows is which one, see [`State::displays_not_locked`].
const NOT_EVERYWHERE: &str = "This session cannot be locked on every display. ";
const WAY_OUT: [&str; 2] = [
    "It may still show your apps, and until it works or is gone you cannot unlock.",
    "Switch that display on, or unplug it. To log out, press Ctrl+Alt+Delete.",
];
const NOTICE_COLOR: [u8; 4] = [0xe0, 0xe0, 0xe0, 0xff];
/// What the user is told over a locked session.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Notice {
    #[default]
    None,
    /// That there is no working lock screen.
    Missing,
    /// That a display does not show that the session is locked, for which no locker
    /// can be told that it is, and none unlock.
    NotEverywhere,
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
    /// Whether the desktop may still be on a screen, and so the bus is yet to be told
    /// that the session is locked.
    unreported: bool,
    /// The outputs that were given a frame since the session was locked.
    painted: HashSet<wlr::OutputId>,
    /// When it is too long for the desktop to be gone from every screen.
    unreported_at: Option<Instant>,
    /// Whether it was too long.
    late: bool,
    /// How often the session was locked.
    count: u32,
    record: LockRecord,
    /// Until the running display has seen its request.
    boot: Option<BootLock>,
    /// The next lock is the compositor's own, see [`crate::sleep`]: nobody is
    /// there to show anything on it.
    own: bool,
    /// Until when an unlock comes too late, as the machine is about to sleep.
    asleep_until: Option<Instant>,
    /// Whether it was unlocked then, and the compositor's own lock is not there yet.
    again: bool,
    /// Whether a locker asked for this lock.
    asked: bool,
    /// The mapped lock surfaces.
    surfaces: HashSet<wlr::SurfaceId>,
    /// Whether what names the locker is damaged.
    locker_damaged: bool,
    /// Whether the user said that the lock screen is of no use.
    broken: bool,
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
        self.is_shown() && !self.broken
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

    /// Whether what `wlr` would paint now is the desktop, though the session is locked.
    pub(crate) fn is_to_come(&self) -> bool {
        self.boot_lock_is_missing() || self.again
    }

    /// Have the timer fire at whatever is due next, if anything is.
    fn set_timer(&self) {
        use rustix::time::{Itimerspec, TimerfdTimerFlags, Timespec, timerfd_settime};
        let Some((timer, _)) = &self.timer else {
            return;
        };
        let due = [self.missing_at, self.unreported_at, self.asked_until];
        let due = due.into_iter().flatten();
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

    /// Come up locked, and expect the lock that `boot` asked for. Nothing is painted
    /// before that is there: only then does `wlr` hide the desktop.
    pub fn start_locked(&mut self, boot: BootLock) {
        self.session_locked = true;
        self.lock_screen.boot = Some(boot);
        self.enter_lock();
    }

    /// The machine is about to sleep, or that is over. In between nobody unlocks: it would
    /// lie there with the desktop open.
    ///
    /// It `takes` this long at most. A session that never hears of the end would stay locked
    /// for good.
    pub(crate) fn expect_sleep(&mut self, takes: Option<Duration>) {
        // This clock stands still while the machine sleeps. Where it does not, as in some
        // kinds of suspend-to-idle, that ends too early.
        self.lock_screen.asleep_until = takes.map(|takes| Instant::now() + takes);
    }

    pub(crate) fn sleep_is_near(&self) -> bool {
        let until = self.lock_screen.asleep_until;
        until.is_some_and(|until| Instant::now() < until)
    }

    /// The locker has unlocked while the machine is about to sleep. `wlr` leaves no say in
    /// that. So the session goes on as a locked one whose locker is gone, and nothing is
    /// painted, until the compositor has the lock itself.
    pub(crate) fn lock_again(&mut self) {
        tracing::warn!("unlocked while the machine is about to sleep; locking again");
        self.lock_screen.again = true;
        self.lock_screen.own = true;
        self.lock_screen.asked = false;
        self.lock_screen.broken = false;
        self.expect_lock_screen();
        let Some(socket) = &self.socket else {
            return;
        };
        let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR").unwrap_or_default();
        let socket = Path::new(&runtime_dir).join(socket);
        // It waits for the loop, which this is. Whoever comes first will do: the session
        // daemon starts a locker, as there is none.
        let locking = std::thread::Builder::new().spawn(move || {
            while let Err(err) = take(&socket) {
                tracing::error!(%err, "cannot lock the session again; trying again");
                std::thread::sleep(NOTICE_DELAY);
            }
        });
        if let Err(err) = locking {
            tracing::error!(%err, "cannot lock the session again; a locker has to");
        }
    }

    pub(crate) fn enter_lock(&mut self) {
        // First of all: a crash from here on must not unlock.
        self.lock_screen.record.set(true);
        self.lock_screen.again = false;
        self.lock_screen.count = self.lock_screen.count.wrapping_add(1);
        self.lock_screen.unreported = true;
        self.lock_screen.painted.clear();
        self.lock_screen.late = false;
        self.lock_screen.unreported_at = Some(Instant::now() + NOTICE_DELAY);
        self.lock_screen.broken = false;
        let own = std::mem::take(&mut self.lock_screen.own);
        self.lock_screen.asked = !own && self.lock_screen.boot.is_none();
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
        self.lock_screen.asked = false;
        self.lock_screen.broken = false;
        self.lock_screen.missing_at = None;
        self.lock_screen.unreported_at = None;
        self.lock_screen.late = false;
        self.lock_screen.unreported = false;
        self.set_notice(Notice::None);
    }

    /// Whether the session is locked and no output shows the desktop any more. One
    /// that is lit later does not show it either.
    /// This is what others are told, who may put the machine to sleep on it.
    pub(crate) fn is_locked(&self) -> bool {
        self.session_locked && !self.lock_screen.unreported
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

    /// Tell the bus of the lock once it is there to see.
    pub(crate) fn lock_presented(&mut self) {
        if self.session_locked && std::mem::take(&mut self.lock_screen.unreported) {
            self.lock_screen.unreported_at = None;
            self.lock_screen.late = false;
            // Also one from before another locker took over.
            if self.lock_screen.notice == Notice::NotEverywhere {
                // One without a lock screen is told of when it is time for that.
                let is_missing = !self.lock_screen.works() && self.lock_screen.missing_at.is_none();
                self.set_notice(if is_missing {
                    Notice::Missing
                } else {
                    Notice::None
                });
            }
            self.lock_screen.set_timer();
            self.tell_of_lock();
        }
    }

    /// An output was given a frame.
    pub(crate) fn output_painted(&mut self, id: wlr::OutputId) {
        if self.session_locked {
            self.lock_screen.painted.insert(id);
        }
    }

    /// Which displays do not work: those that got no frame since the session was
    /// locked. If each got one, it is not known which does not show it.
    fn displays_not_locked(&self) -> String {
        let name = |index| self.outputs.get(index).map(|output| output.name.as_str());
        let painted = &self.lock_screen.painted;
        let unpainted = self
            .output_ids
            .iter()
            .filter(|(id, _)| !painted.contains(id));
        let mut names: Vec<_> = unpainted.filter_map(|(_, index)| name(index)).collect();
        let is_known = !names.is_empty();
        if !is_known {
            names = self.output_ids.values().filter_map(name).collect();
        }
        names.sort_unstable();
        let what = match is_known || names.len() == 1 {
            true => "Not working",
            false => "At least one of these is not working",
        };
        format!("{what}: {}", names.join(", "))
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

    /// Whether a client may lock the session, and so unlock it.
    ///
    /// Not one in a sandbox. A session that is locked already is taken over only by
    /// this process, as [`BootLock`] and [`take`] do, or through the socket that
    /// [`open_locker_socket`] opened: anyone else would open it.
    pub(crate) fn may_lock(&self, asker: Asker) -> bool {
        match asker {
            Asker::Ours => true,
            Asker::Sandboxed => false,
            Asker::Other => !self.session_locked,
        }
    }

    /// The lock screen is of no use, and only another locker changes that.
    fn break_lock_screen(&mut self) {
        self.lock_screen.broken = true;
        self.expect_lock_screen();
        self.have_lock_screen_looked_at();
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
        let is_one = self
            .wayland
            .runtime()
            .is_some_and(|rt| rt.lock_surface(id).is_some());
        if !is_one {
            return;
        }
        self.lock_screen.surfaces.insert(id);
        // It came out on top.
        self.remove_notice_nodes();
        self.place_lock_notice();
        if self.lock_screen.works() {
            self.lock_screen.missing_at = None;
            self.lock_screen.set_timer();
            if self.lock_screen.notice == Notice::Missing {
                self.set_notice(self.standing_notice());
            }
        }
    }

    pub(crate) fn lock_surface_gone(&mut self, id: wlr::SurfaceId) {
        let known = self.lock_screen.surfaces.remove(&id);
        if known && !self.lock_screen.is_shown() && self.session_locked {
            // The locker went, or every output did.
            self.lock_screen.asked = false;
            self.lock_screen.broken = false;
            self.expect_lock_screen();
        }
    }

    /// Take a key press while the session is locked. Whatever the lock screen is
    /// thought to be doing, the user gets to the notice, and from there out.
    pub(crate) fn lock_key(&mut self, mods: crate::input::Modifiers, keysym: u32) -> LockKey {
        use crate::input::{Modifiers, key_name_to_keysym};
        use xkbcommon::xkb::keysyms::KEY_Terminate_Server;
        let is_chord = mods.contains(Modifiers::CTRL | Modifiers::ALT);
        let asked = self.lock_screen.notice == Notice::Asked;
        if is_chord && keysym == key_name_to_keysym("KEY_Delete") {
            if asked {
                tracing::warn!("the user has the lock screen replaced");
                self.break_lock_screen();
                self.set_notice(self.standing_notice());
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
        if !crate::input::is_a_modifier(keysym) {
            self.dismiss_notice();
        }
        LockKey::Pass
    }

    fn dismiss_notice(&mut self) {
        self.set_notice(self.standing_notice());
    }

    /// What there is to say of the lock screen as it is.
    fn standing_notice(&self) -> Notice {
        if self.lock_screen.late {
            Notice::NotEverywhere
        } else if self.lock_screen.works() {
            Notice::None
        } else {
            Notice::Missing
        }
    }

    /// Something was to have happened by now.
    pub(crate) fn lock_timer_fired(&mut self) {
        let now = Instant::now();
        let is_due = |at: Option<Instant>| at.is_some_and(|at| at <= now);
        if is_due(self.lock_screen.asked_until) {
            self.dismiss_notice();
        }
        if is_due(self.lock_screen.missing_at) {
            self.lock_screen.missing_at = None;
            self.miss_lock_screen();
        }
        if is_due(self.lock_screen.unreported_at) {
            self.lock_screen.unreported_at = None;
            self.miss_displays();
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
        if self.lock_screen.notice != Notice::Asked {
            self.set_notice(self.standing_notice());
        }
    }

    /// A display has not shown for a while that the session is locked. Say so: the
    /// locker is not told either, and one that is not may not unlock.
    fn miss_displays(&mut self) {
        if !self.session_locked || !self.lock_screen.unreported {
            return;
        }
        let displays = self.displays_not_locked();
        tracing::error!(%displays, "the session is locked, but not shown to be on every display");
        self.lock_screen.late = true;
        if self.lock_screen.notice != Notice::Asked {
            self.set_notice(Notice::NotEverywhere);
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

    pub(crate) fn set_locker_damaged(&mut self, is_damaged: bool) {
        if std::mem::replace(&mut self.lock_screen.locker_damaged, is_damaged) != is_damaged {
            self.remove_notice_nodes();
            self.place_lock_notice();
        }
    }

    /// Put the notice, if there is one, in the middle of every output there is
    /// now. Call this when they changed.
    pub(crate) fn place_lock_notice(&mut self) {
        let not_everywhere;
        let text: &[&str] = match self.lock_screen.notice {
            Notice::None => return,
            Notice::Missing if self.lock_screen.locker_damaged => &DAMAGED,
            Notice::Missing => &MISSING,
            Notice::NotEverywhere => {
                not_everywhere = format!("{NOT_EVERYWHERE}{}.", self.displays_not_locked());
                &[&not_everywhere, WAY_OUT[0], WAY_OUT[1]]
            }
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

    #[test]
    fn a_locked_session_is_taken_over_by_our_own_connections_only() {
        let (events, _received) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), events);
        let (own, other) = (Some(std::process::id()), Some(1));
        let ours = Some((Some(ENGINE), Some(secret().expect("a secret"))));
        let claimed = Some((Some(ENGINE), Some("0")));
        let nameless = Some((Some(ENGINE), None));
        let flatpak = Some((Some("org.flatpak"), None));
        let stolen = Some((Some("org.flatpak"), ours.and_then(|(_, secret)| secret)));
        for (pid, context, unlocked, locked) in [
            (own, None, true, true),
            (other, None, true, false),
            (None, None, true, false),
            (other, ours, true, true),
            (other, claimed, false, false),
            (other, nameless, false, false),
            (other, flatpak, false, false),
            (other, stolen, false, false),
            (own, flatpak, false, false),
        ] {
            let asker = Asker::new(pid, context);
            for (is_locked, may) in [(false, unlocked), (true, locked)] {
                state.session_locked = is_locked;
                assert_eq!(
                    state.may_lock(asker),
                    may,
                    "{is_locked} {pid:?} {context:?}"
                );
            }
        }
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

    /// None is started again if it is not known which.
    #[test]
    fn a_damaged_locker_is_said_on_the_locked_screen() {
        crate::state::with_headless_outputs(
            1,
            |state| {
                state.session_locked = true;
                state.enter_lock();
                state.set_notice(Notice::Missing);
            },
            |state, _| {
                let lines = |state: &State| state.lock_screen.notice_nodes.len();
                assert_eq!(lines(state), MISSING.len(), "control");
                state.handle_command(crate::dbus::DbCommand::LockerDamaged(true));
                assert_eq!(lines(state), DAMAGED.len());
                state.handle_command(crate::dbus::DbCommand::LockerDamaged(false));
                assert_eq!(lines(state), MISSING.len(), "it is repaired");
            },
        );
    }

    /// Whoever is not told that sleep is over must not lock the user out for good.
    #[test]
    fn sleep_is_not_near_for_ever() {
        let (events, _) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), events);
        assert!(!state.sleep_is_near());
        let takes = Duration::from_secs(60);
        state.expect_sleep(Some(takes));
        assert!(state.sleep_is_near());
        let until = state.lock_screen.asleep_until.expect("it is near");
        assert!(until <= Instant::now() + takes);
        state.lock_screen.asleep_until = until.checked_sub(takes);
        assert!(!state.sleep_is_near());
    }

    /// Before it has the lock, `wlr` would paint the desktop.
    #[test]
    fn nothing_is_painted_before_the_lock_that_was_asked_for_at_the_start() {
        crate::state::with_headless_outputs(
            1,
            |_| {},
            |state, runtime| {
                let (ours, _) = UnixStream::pair().expect("pair");
                let connection = Connection::from_socket(ours).expect("connection");
                state.start_locked(BootLock {
                    queue: connection.new_event_queue(),
                    connection,
                    client: Client::default(),
                });
                let id = *state.output_ids.keys().next().expect("an output");
                let output = runtime.output(id).expect("it is there");
                wlr::OutputHandler::frame(state, &output);
                assert!(state.lock_screen.painted.is_empty());
                state.boot_lock_arrived();
                wlr::OutputHandler::frame(state, &output);
                assert!(state.lock_screen.painted.contains(&id), "control");
            },
        );
    }

    /// The same goes for the time from an unlock that comes too late to the lock that follows.
    // Mutation checks: paint meanwhile, or leave what the locker before was like.
    #[test]
    fn nothing_is_painted_before_it_is_locked_again() {
        crate::state::with_headless_outputs(
            1,
            |_| {},
            |state, runtime| {
                state.session_locked = true;
                state.enter_lock();
                state.lock_screen.broken = true;
                assert!(state.lock_screen.asked, "control: a locker's");
                state.expect_sleep(Some(Duration::from_secs(60)));
                wlr::SeatHandler::session_lock_changed(state, false);
                assert!(state.session_locked);
                assert_eq!(state.lock_screen_state(), LockScreenState::Absent);
                let id = *state.output_ids.keys().next().expect("an output");
                let output = runtime.output(id).expect("it is there");
                wlr::OutputHandler::frame(state, &output);
                assert!(state.lock_screen.painted.is_empty());
                wlr::SeatHandler::session_lock_changed(state, true);
                assert!(!state.lock_screen.asked, "it is the compositor's own");
                wlr::OutputHandler::frame(state, &output);
                assert!(state.lock_screen.painted.contains(&id), "control");
            },
        );
    }

    #[test]
    fn the_display_that_does_not_show_the_lock_is_named() {
        crate::state::with_headless_outputs(
            2,
            |_| {},
            |state, _| {
                state.session_locked = true;
                state.enter_lock();
                let all = "Not working: HEADLESS-1, HEADLESS-2";
                assert_eq!(state.displays_not_locked(), all);
                let first = state.output_ids.iter().map(|(id, index)| (*index, *id));
                let (index, first) = first.min_by_key(|(index, _)| *index).expect("one");
                let first_name = state.outputs[&index].name.clone();
                state.output_painted(first);
                let left = state.displays_not_locked();
                assert!(!left.contains(&first_name) && !left.contains(','), "{left}");
                // Each has one, and one of them still is not on the screen.
                for id in state.output_ids.clone().into_keys() {
                    state.output_painted(id);
                }
                let any = "At least one of these is not working: HEADLESS-1, HEADLESS-2";
                assert_eq!(state.displays_not_locked(), any);
                state.enter_lock();
                state.output_painted(first);
                assert_eq!(state.displays_not_locked(), left, "each lock anew");
            },
        );
    }

    /// Whoever holds the lock by then.
    #[test]
    fn the_notice_goes_once_every_display_shows_the_lock() {
        crate::state::with_headless_outputs(
            1,
            |_| {},
            |state, _| {
                for has_other_locker in [false, true] {
                    state.session_locked = true;
                    state.enter_lock();
                    state.miss_displays();
                    assert_eq!(state.lock_screen.notice, Notice::NotEverywhere);
                    if has_other_locker {
                        state.enter_lock();
                        assert_eq!(state.lock_screen.notice, Notice::NotEverywhere);
                    }
                    state.lock_presented();
                    assert_eq!(state.lock_screen.notice, Notice::None);
                }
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
                state.lock_presented();
                let (reply, is_locked) = crossbeam_channel::bounded(1);
                state.handle_command(crate::dbus::DbCommand::SessionLocked { reply });
                assert_eq!(is_locked.try_recv(), Ok(true));
                assert_eq!(told(), 1);
                state.break_lock_screen();
                assert_eq!(told(), 1, "and now it is looked at at once");
            },
        );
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
