//! The `org.icedtea.Compositor` client seam.
//!
//! The session daemon reads the compositor's lock state and asks it to end the
//! session through [`WmClient`], so both actions are unit-testable with
//! [`RecordingWm`] and no session bus. [`ZbusWmClient`] is the production
//! adapter over `zbus::blocking::Connection::session()`, mirroring
//! `shell/src/compositor_client.rs`'s `CompositorProxy`.

use icedtea_contract::LockScreenState;
use std::io;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use icedtea_contract::{
    COMPOSITOR_BUS_NAME, COMPOSITOR_CONTRACT_VERSION, COMPOSITOR_IFACE, COMPOSITOR_PATH,
};
use icedtea_registry::bus::PATIENCE;
use icedtea_registry::signals::{Heard, Signals};
use zbus::Message;
use zbus::blocking::Connection;
use zbus::zvariant::OwnedValue;

/// First delay between lock-change re-subscription attempts.
const LOCK_CHANGED_BACKOFF: Duration = Duration::from_millis(500);
/// Ceiling on the lock-change re-subscription backoff.
const LOCK_CHANGED_BACKOFF_MAX: Duration = Duration::from_secs(8);

/// Deadline on every method call this client makes.
///
/// `IsLocked` is polled inside the pre-sleep wait; without a bound a stalled
/// compositor would hold that wait — and therefore the sleep delay inhibitor —
/// open indefinitely, defeating the 3s budget. 750ms keeps the worst case
/// (`SLEEP_LOCK_BUDGET` + one in-flight call = 3.75s) under logind's 5s
/// `InhibitDelayMaxSec`, and is ample for a healthy compositor's reply.
/// `Quit` is bounded too: a wedged compositor must not hang the logout CLI.
pub const COMPOSITOR_CALL_TIMEOUT: Duration = Duration::from_millis(750);

/// Wire member for [`WmClient::is_locked`], kept named so the pin test below
/// can check it against the compositor's `IsLocked` introspection test
/// (`compositor/src/dbus.rs`'s `is_locked_is_exposed_as_is_locked_with_bool_out`).
const IS_LOCKED_MEMBER: &str = "IsLocked";

/// Wire member for [`WmClient::quit`], pinned the same way against
/// `compositor/src/dbus.rs`'s `Quit` introspection test.
const QUIT_MEMBER: &str = "Quit";

/// Wire members for [`WmClient::lock_screen`] and
/// [`WmClient::wayland_display`]; `tests/wm_real_compositor.rs` calls them.
const LOCK_SCREEN_MEMBER: &str = "LockScreen";
const WAYLAND_DISPLAY_MEMBER: &str = "WaylandDisplay";
const LOCKER_DISPLAY_MEMBER: &str = "LockerDisplay";
const LOCK_COUNT_MEMBER: &str = "LockCount";

/// Wire member for the compositor's `SessionLockChanged(bool)` signal
/// (`(seq, locked)` on the wire, `compositor/src/dbus.rs`'s emitter arm).
/// Named so the subscription's match rule and the pin test below agree; the
/// real guard is the compositor's own signal/emitter test.
const SESSION_LOCK_CHANGED_MEMBER: &str = "SessionLockChanged";

/// A tri-state read of the compositor's lock state.
///
/// Unlike [`WmClient::is_locked`], which collapses every failure to `false`,
/// this distinguishes "the compositor answered unlocked" from "the compositor
/// could not be reached", so the pre-sleep wait can tell a slow locker from an
/// unreachable compositor instead of guessing from call latency.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockState {
    /// The compositor confirms the session is locked.
    Locked,
    /// The compositor answered that the session is unlocked.
    Unlocked,
    /// The compositor could not be reached, or its reply could not be decoded.
    Unreachable,
}

/// Whether the session is locked, and what its lock screen is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockScreen {
    Unlocked,
    Locked(LockScreenState),
    /// The compositor did not answer. It says nothing about the lock: a
    /// compositor that is started again comes back locked.
    Unreachable,
}

/// How often a compositor was locked since it started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockCount {
    pub locks: u32,
    /// Its name on the bus, which no other one ever has.
    pub compositor: String,
}

impl LockCount {
    /// Whether the session was locked between this one and `now`. `None` if there is another
    /// compositor by then, whose count says nothing about that.
    #[must_use]
    pub fn has_changed(&self, now: &Self) -> Option<bool> {
        (self.compositor == now.compositor).then_some(self.locks != now.locks)
    }
}

/// The compositor operations the session daemon needs, abstracted so the
/// service depends on behavior a test can record rather than a live session
/// bus.
pub trait WmClient {
    /// Whether the session is currently locked, and the desktop off every screen
    /// (`org.icedtea.Compositor`'s `IsLocked`). [`Self::lock_screen`] tells of a
    /// lock before that. Every failure collapses to `false`, never a panic on a
    /// foreign dispatch thread.
    fn is_locked(&self) -> bool;
    /// A tri-state lock-state read. The provided default delegates to
    /// [`Self::is_locked`] (`true` → [`LockState::Locked`], `false` →
    /// [`LockState::Unlocked`]), so a double that does not model
    /// unreachability compiles unchanged; [`ZbusWmClient`] overrides it to
    /// report [`LockState::Unreachable`] on a call/decode failure.
    fn lock_state(&self) -> LockState {
        if self.is_locked() {
            LockState::Locked
        } else {
            LockState::Unlocked
        }
    }
    /// [`Self::lock_state`], and whether there is a lock screen. A double that
    /// does not model one has it.
    fn lock_screen(&self) -> LockScreen {
        match self.lock_state() {
            LockState::Locked => LockScreen::Locked(LockScreenState::Shown),
            LockState::Unlocked => LockScreen::Unlocked,
            LockState::Unreachable => LockScreen::Unreachable,
        }
    }
    /// The Wayland socket of the compositor that is running now. This daemon
    /// outlives a compositor that crashes, and the next one may have found the
    /// old name still taken.
    fn wayland_display(&self) -> Option<String> {
        None
    }
    /// The socket by which it knows this daemon's lockers, for them alone.
    fn locker_display(&self) -> Option<String> {
        None
    }
    /// How often it was locked. `None` if the compositor does not tell.
    fn lock_count(&self) -> Option<LockCount> {
        None
    }
    /// End the session through the compositor's `Quit` path. Returns whether
    /// the call was issued: a dead bus means the session is already going away
    /// (`false`), never a panic.
    fn quit(&self) -> bool;
    /// Subscribe to the compositor's `SessionLockChanged(bool)` signal,
    /// invoking `on_change(locked)` on a dedicated thread for every change. Some may have
    /// been missed before it is subscribed, each time, so it then calls `on_look` with how
    /// things are, unless a change told that first.
    ///
    /// Provided (rather than required) so existing test doubles — including
    /// ones a sibling owns — compile unchanged; a double that does not model
    /// the subscription inherits the error-returning default. `ZbusWmClient`
    /// overrides it with the real signal-match loop. `main` consumes this to
    /// kill a still-running locker on an external unlock that arrives without
    /// a matching logind `Unlock`.
    fn subscribe_lock_changed(
        &self,
        _on_look: Box<dyn FnMut(LockScreen) + Send + 'static>,
        _on_change: Box<dyn FnMut(bool) + Send + 'static>,
    ) -> io::Result<JoinHandle<()>> {
        Err(io::Error::other(
            "this WmClient does not support lock-change subscriptions",
        ))
    }
}

/// Opens the bus of the compositor.
type Connect = Arc<dyn Fn() -> zbus::Result<Connection> + Send + Sync>;

/// The connection for the calls, if it is there, and whether one is being opened.
#[derive(Default)]
struct Line {
    conn: Option<Connection>,
    is_opening: bool,
}

/// The production [`WmClient`] over the session bus.
pub struct ZbusWmClient {
    line: Arc<(Mutex<Line>, Condvar)>,
    connect: Connect,
}

/// Compare the compositor's advertised contract revision against the one this
/// binary was compiled with, returning a description of the mismatch or `None`
/// when they agree.
///
/// `remote` is `None` when the compositor does not expose the `Version`
/// property at all — a build older than the property — which is itself a
/// mismatch worth naming. Mirrors
/// `shell/src/compositor_client.rs::version_mismatch` so both clients name the
/// same skew the same way; never fatal here, because a signature-compatible
/// skew still works and the daemon has no restart authority over the
/// compositor.
pub fn version_mismatch(remote: Option<u32>, local: u32) -> Option<String> {
    match remote {
        Some(v) if v == local => None,
        Some(v) => Some(format!(
            "compositor speaks org.icedtea.Compositor contract v{v}, this session daemon was \
             built for v{local}; restart whichever side is stale"
        )),
        None => Some(format!(
            "compositor exposes no org.icedtea.Compositor `Version` property (a build older than \
             contract v{local}); restart it"
        )),
    }
}

/// Whether a compositor says with this error that it has no such property.
fn is_without_property(error: &str) -> bool {
    let names = [
        "UnknownProperty",
        "UnknownInterface",
        "UnknownObject",
        "UnknownMethod",
        "InvalidArgs",
    ];
    let error = error.strip_prefix("org.freedesktop.DBus.Error.");
    error.is_some_and(|error| names.contains(&error))
}

impl ZbusWmClient {
    /// Open the session bus with [`COMPOSITOR_CALL_TIMEOUT`] on every call
    /// made through it. `Err` if the bus is unavailable.
    pub fn new() -> zbus::Result<Self> {
        Self::with_connections(|| {
            let bus = zbus::connection::Builder::session()?;
            icedtea_registry::bus::connect(bus, COMPOSITOR_CALL_TIMEOUT)
        })
    }

    /// Build over the bus that `connect` opens, for the calls and for each
    /// subscription, and read the compositor's advertised contract `Version` once, warning — never
    /// failing — on a mismatch. The fake-compositor tests use this seam;
    /// production calls [`Self::new`].
    pub fn with_connections(
        connect: impl Fn() -> zbus::Result<Connection> + Send + Sync + 'static,
    ) -> zbus::Result<Self> {
        let line = Line {
            conn: Some(connect()?),
            is_opening: false,
        };
        let client = Self {
            line: Arc::new((Mutex::new(line), Condvar::new())),
            connect: Arc::new(connect),
        };
        if let Some(complaint) = client.contract_mismatch() {
            tracing::warn!("{complaint}");
        }
        Ok(client)
    }

    /// The contract mismatch between the compositor and this build, or `None`
    /// when they agree. Public so the `wm_bus` test can pin the v6 case.
    pub fn contract_mismatch(&self) -> Option<String> {
        match self.read_contract_version() {
            Ok(remote) => version_mismatch(remote, COMPOSITOR_CONTRACT_VERSION),
            Err(err) => Some(format!(
                "the compositor does not say which contract it speaks: {err}"
            )),
        }
    }

    /// Read the compositor's advertised `Version` property. `None` when it has none —
    /// itself reported as a mismatch by [`version_mismatch`].
    ///
    /// # Errors
    ///
    /// When it does not answer, or is not there, or the bus refuses.
    pub fn read_contract_version(&self) -> zbus::Result<Option<u32>> {
        // Not through a proxy that caches: to fill that takes a call without a time limit.
        let get = (COMPOSITOR_IFACE, "Version");
        let reply = self.conn()?.call_method(
            Some(COMPOSITOR_BUS_NAME),
            COMPOSITOR_PATH,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &get,
        );
        let version = match reply {
            Ok(reply) => reply.body().deserialize::<OwnedValue>()?,
            Err(zbus::Error::MethodError(name, ..)) if is_without_property(&name) => {
                return Ok(None);
            }
            Err(err) => return Err(err),
        };
        Ok(version.try_into().ok())
    }

    /// The connection for the calls, which is opened anew if the bus dropped it. That may take
    /// longer than a call may: it is there for a later one then.
    fn conn(&self) -> zbus::Result<Connection> {
        let (line, is_opened) = &*self.line;
        let mut now = line.lock().unwrap_or_else(PoisonError::into_inner);
        now.conn = now.conn.take().filter(|conn| !conn.is_closed());
        if let Some(conn) = &now.conn {
            return Ok(conn.clone());
        }
        if !now.is_opening {
            let (line, connect) = (Arc::clone(&self.line), Arc::clone(&self.connect));
            std::thread::Builder::new()
                .name("icedtea-session-wm-connect".to_string())
                .spawn(move || {
                    let opened = connect();
                    if let Err(err) = &opened {
                        tracing::warn!(%err, "cannot open the bus of the compositor again");
                    }
                    let (line, is_opened) = &*line;
                    let mut now = line.lock().unwrap_or_else(PoisonError::into_inner);
                    now.conn = opened.ok();
                    now.is_opening = false;
                    is_opened.notify_all();
                })?;
            now.is_opening = true;
        }
        let is_opening = |now: &mut Line| now.is_opening;
        let (now, _) = is_opened
            .wait_timeout_while(now, COMPOSITOR_CALL_TIMEOUT, is_opening)
            .unwrap_or_else(PoisonError::into_inner);
        let conn = now.conn.clone();
        conn.ok_or_else(|| zbus::Error::Failure("no connection to the compositor".to_string()))
    }

    fn call(&self, member: &str) -> zbus::Result<zbus::Message> {
        self.conn()?.call_method(
            Some(COMPOSITOR_BUS_NAME),
            COMPOSITOR_PATH,
            Some(COMPOSITOR_IFACE),
            member,
            &(),
        )
    }
}

/// What an answer to `LockScreen` says, if it is one.
fn lock_screen_of(reply: &Message) -> Option<LockScreen> {
    match reply.body().deserialize::<(bool, u8)>().ok()? {
        (false, _) => Some(LockScreen::Unlocked),
        (true, state) => LockScreenState::from_wire(state).map(LockScreen::Locked),
    }
}

impl WmClient for ZbusWmClient {
    /// One decode path: [`Self::lock_state`] owns the timeout and the
    /// call/decode logging, and this collapses its tri-state to the bool the
    /// trait promises (anything but a confirmed lock is `false`).
    fn is_locked(&self) -> bool {
        matches!(self.lock_state(), LockState::Locked)
    }

    fn lock_state(&self) -> LockState {
        let msg = match self.call(IS_LOCKED_MEMBER) {
            Ok(msg) => msg,
            Err(err) => {
                tracing::warn!(
                    ?err,
                    "IsLocked call failed; treating the compositor as unreachable"
                );
                return LockState::Unreachable;
            }
        };
        match msg.body().deserialize::<bool>() {
            Ok(true) => LockState::Locked,
            Ok(false) => LockState::Unlocked,
            Err(err) => {
                tracing::warn!(
                    ?err,
                    "IsLocked reply decode failed; treating the compositor as unreachable"
                );
                LockState::Unreachable
            }
        }
    }

    fn lock_screen(&self) -> LockScreen {
        match self.call(LOCK_SCREEN_MEMBER) {
            Ok(reply) => lock_screen_of(&reply).unwrap_or(LockScreen::Unreachable),
            Err(err) => {
                tracing::debug!(%err, "the compositor does not tell whether it is locked");
                LockScreen::Unreachable
            }
        }
    }

    fn wayland_display(&self) -> Option<String> {
        let name = self
            .call(WAYLAND_DISPLAY_MEMBER)
            .and_then(|reply| reply.body().deserialize::<String>());
        name.inspect_err(|err| tracing::warn!(%err, "the compositor does not tell its socket"))
            .ok()
    }

    fn locker_display(&self) -> Option<String> {
        let path = self
            .call(LOCKER_DISPLAY_MEMBER)
            .and_then(|reply| reply.body().deserialize::<String>());
        path.inspect_err(|err| tracing::warn!(%err, "no socket for the locker"))
            .ok()
    }

    fn lock_count(&self) -> Option<LockCount> {
        let reply = self
            .call(LOCK_COUNT_MEMBER)
            .and_then(|reply| Ok((reply.body().deserialize::<u32>()?, reply)));
        let (locks, reply) = reply
            .inspect_err(|err| tracing::warn!(%err, "the compositor does not count its locks"))
            .ok()?;
        // Of the one that answered, whoever has its name by now.
        let compositor = reply.header().sender()?.to_string();
        Some(LockCount { locks, compositor })
    }

    /// Over a connection of its own: a compositor that hangs and goes on later refuses who has
    /// left by then, and does not end the session long after somebody asked for that.
    fn quit(&self) -> bool {
        let Ok(conn) = (self.connect)() else {
            return false;
        };
        let (name, iface) = (Some(COMPOSITOR_BUS_NAME), Some(COMPOSITOR_IFACE));
        let asked = conn.call_method(name, COMPOSITOR_PATH, iface, QUIT_MEMBER, &());
        let _ = conn.close();
        asked.is_ok()
    }

    fn subscribe_lock_changed(
        &self,
        mut on_look: Box<dyn FnMut(LockScreen) + Send + 'static>,
        mut on_change: Box<dyn FnMut(bool) + Send + 'static>,
    ) -> io::Result<JoinHandle<()>> {
        let connect = Arc::clone(&self.connect);
        std::thread::Builder::new()
            .name("icedtea-session-wm-lock".to_string())
            .spawn(move || supervise_lock_changed_loop(&connect, &mut *on_look, &mut *on_change))
    }
}

/// Keep [`run_lock_changed_loop_on`] subscribed for the daemon's lifetime.
///
/// Mirrors `logind`'s supervised loop in shape — a clean stream end is not
/// silent and the subscription is re-established with capped exponential
/// backoff — but deliberately does *not* take the process down after a fixed
/// number of attempts. This is an auxiliary cross-check, not the primary lock
/// driver, and lock state is still observable through `WmClient::lock_state`;
/// killing the daemon (and with it the logind inhibit wiring) because the
/// compositor's signal stream is unavailable would be strictly worse than
/// logging that the cross-check is degraded. Never returns. Each try has a connection of its
/// own (see [`Signals`]).
fn supervise_lock_changed_loop(
    connect: &Connect,
    on_look: &mut (dyn FnMut(LockScreen) + Send),
    on_change: &mut (dyn FnMut(bool) + Send),
) {
    let mut backoff = LOCK_CHANGED_BACKOFF;
    loop {
        let ended = connect().and_then(|conn| {
            zbus::block_on(run_lock_changed_loop_on(
                conn.into_inner(),
                on_look,
                on_change,
            ))
        });
        match ended {
            Ok(()) => {
                tracing::warn!("compositor SessionLockChanged stream ended cleanly; re-subscribing")
            }
            Err(err) => tracing::warn!(
                %err,
                "compositor SessionLockChanged subscription failed; re-subscribing"
            ),
        }
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(LOCK_CHANGED_BACKOFF_MAX);
    }
}

/// Subscribe to `org.icedtea.Compositor`'s `SessionLockChanged(bool)` on
/// `conn` and forward every change to `on_change`.
///
/// Changes may have been missed by then, so `on_look` is called with what `LockScreen` says,
/// unless a change tells that first (see [`Signals::follow`]).
///
/// Only what the owner of [`COMPOSITOR_BUS_NAME`] says counts (see [`Signals`]): a forged
/// `SessionLockChanged(false)` would drive the locker down. Bodies that are
/// not `(seq, locked)` are ignored (no panic). Public so `session/tests/wm_bus.rs` can drive it on a
/// private bus.
pub async fn run_lock_changed_loop_on(
    conn: zbus::Connection,
    on_look: &mut (dyn FnMut(LockScreen) + Send),
    on_change: &mut (dyn FnMut(bool) + Send),
) -> zbus::Result<()> {
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(COMPOSITOR_BUS_NAME)?
        .interface(COMPOSITOR_IFACE)?
        .path(COMPOSITOR_PATH)?
        .member(SESSION_LOCK_CHANGED_MEMBER)?
        .build();
    let signals = Signals::subscribe(conn, COMPOSITOR_BUS_NAME, rule, Some(PATIENCE)).await?;
    let ask = |compositor: &str| {
        Message::method_call(COMPOSITOR_PATH, LOCK_SCREEN_MEMBER)?
            .destination(compositor.to_string())?
            .interface(COMPOSITOR_IFACE)?
            .build(&())
    };
    let hear = |heard: Heard<'_>| match heard {
        Heard::Signal(message) => {
            let change = message.body().deserialize::<(u64, bool)>();
            if let Ok((_seq, locked)) = change {
                on_change(locked);
            }
            change.is_ok()
        }
        Heard::Answer(answer) => lock_screen_of(answer).map(&mut *on_look).is_some(),
    };
    signals.follow(ask, hear).await;
    Ok(())
}

/// One recorded interaction with the [`WmClient`] seam.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WmCall {
    IsLocked,
    Quit,
    SubscribeLockChanged,
}

/// A stored lock-change subscriber, wrapped so the double stays `Debug`.
struct StoredCallback(Box<dyn FnMut(bool) + Send + 'static>);

impl std::fmt::Debug for StoredCallback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StoredCallback(..)")
    }
}

/// A [`WmClient`] test double: records every call in order and answers with a
/// configured lock state. The whole service surface is testable against this
/// with no real D-Bus. A subscribed lock-change callback is retained so a test
/// can deliver a compositor signal with [`RecordingWm::fire_lock_changed`].
#[derive(Debug, Clone)]
pub struct RecordingWm {
    locked: bool,
    quit_result: bool,
    calls: Arc<Mutex<Vec<WmCall>>>,
    lock_changed: Arc<Mutex<Option<StoredCallback>>>,
}

impl RecordingWm {
    /// Build a recording double that reports `locked` from `is_locked` and
    /// succeeds at `quit`.
    pub fn new(locked: bool) -> Self {
        Self::with_quit_result(locked, true)
    }

    /// Build a recording double whose `quit` returns `quit_result`, so the
    /// service's "compositor unreachable" path is testable.
    pub fn with_quit_result(locked: bool, quit_result: bool) -> Self {
        Self {
            locked,
            quit_result,
            calls: Arc::new(Mutex::new(Vec::new())),
            lock_changed: Arc::new(Mutex::new(None)),
        }
    }

    /// Every call recorded so far, in order.
    pub fn calls(&self) -> Vec<WmCall> {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Deliver a compositor `SessionLockChanged(locked)` to the retained
    /// subscriber (if any); a no-op when nothing subscribed.
    pub fn fire_lock_changed(&self, locked: bool) {
        let mut guard = self.lock_changed.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(callback) = guard.as_mut() {
            (callback.0)(locked);
        }
    }

    fn record(&self, call: WmCall) {
        self.calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(call);
    }
}

impl WmClient for RecordingWm {
    fn is_locked(&self) -> bool {
        self.record(WmCall::IsLocked);
        self.locked
    }

    fn quit(&self) -> bool {
        self.record(WmCall::Quit);
        self.quit_result
    }

    fn subscribe_lock_changed(
        &self,
        _on_look: Box<dyn FnMut(LockScreen) + Send + 'static>,
        on_change: Box<dyn FnMut(bool) + Send + 'static>,
    ) -> io::Result<JoinHandle<()>> {
        self.record(WmCall::SubscribeLockChanged);
        *self.lock_changed.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(StoredCallback(on_change));
        Ok(std::thread::spawn(|| {}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only the compositor can say that it is too old, and not the bus.
    // Mutation check: take any error but some for that.
    #[test]
    fn an_error_of_the_bus_does_not_make_the_compositor_outdated() {
        for (error, is_outdated) in [
            ("UnknownProperty", true),
            ("UnknownInterface", true),
            ("UnknownObject", true),
            ("UnknownMethod", true),
            ("InvalidArgs", true),
            ("ServiceUnknown", false),
            ("NoReply", false),
            ("TimedOut", false),
            ("Disconnected", false),
            ("AccessDenied", false),
            ("LimitsExceeded", false),
        ] {
            let name = format!("org.freedesktop.DBus.Error.{error}");
            assert_eq!(is_without_property(&name), is_outdated, "{error}");
        }
    }

    /// The double itself: it records what it was asked and answers with the
    /// state it was built with.
    #[test]
    fn recording_wm_reports_and_records_its_lock_state() {
        let wm = RecordingWm::new(true);
        assert!(wm.is_locked());
        assert_eq!(wm.calls(), vec![WmCall::IsLocked]);

        let wm = RecordingWm::new(false);
        assert!(!wm.is_locked());
    }

    #[test]
    fn recording_wm_records_quit_and_reports_it_issued() {
        let wm = RecordingWm::new(false);
        assert!(wm.quit());
        assert_eq!(wm.calls(), vec![WmCall::Quit]);
    }

    #[test]
    fn recording_wm_can_refuse_quit() {
        let wm = RecordingWm::with_quit_result(false, false);
        assert!(!wm.quit());
        assert_eq!(wm.calls(), vec![WmCall::Quit]);
    }

    /// Reminder, not a guard. These literals are only checked against each
    /// other here; the real cross-check is the compositor's own introspection
    /// tests (`compositor/src/dbus.rs`'s `IsLocked`/`Quit` method tests and
    /// its `SessionLockChanged` emitter/signal-name test). If the two sides
    /// ever disagree, the proxy call reaches no method and silently degrades
    /// `is_locked` to `false` / the logout to nothing.
    #[test]
    fn wire_members_are_the_documented_literals() {
        assert_eq!(IS_LOCKED_MEMBER, "IsLocked");
        assert_eq!(QUIT_MEMBER, "Quit");
        assert_eq!(SESSION_LOCK_CHANGED_MEMBER, "SessionLockChanged");
    }

    /// The recording double advertises the subscription so a flow test can
    /// tell that the daemon wired it up, and returns a (detached) handle
    /// without a bus.
    #[test]
    fn recording_wm_records_the_lock_changed_subscription() {
        let wm = RecordingWm::new(false);
        let handle = wm
            .subscribe_lock_changed(Box::new(|_| {}), Box::new(|_| {}))
            .expect("the double supports subscriptions");
        assert_eq!(wm.calls(), vec![WmCall::SubscribeLockChanged]);
        drop(handle);
    }

    /// The default `lock_state` maps the double's `is_locked` flag to
    /// `Locked`/`Unlocked`, so doubles that do not model unreachability keep
    /// working unchanged.
    #[test]
    fn recording_wm_default_lock_state_matches_its_locked_flag() {
        assert_eq!(RecordingWm::new(true).lock_state(), LockState::Locked);
        assert_eq!(RecordingWm::new(false).lock_state(), LockState::Unlocked);
    }

    /// A retained subscriber receives exactly the changes fired at it, in
    /// order, so a flow test can drive the subscription without a bus.
    #[test]
    fn recording_wm_delivers_fired_lock_changes_to_the_subscriber() {
        let wm = RecordingWm::new(false);
        let got = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&got);
        let handle = wm
            .subscribe_lock_changed(
                Box::new(|_| {}),
                Box::new(move |locked| {
                    sink.lock().unwrap_or_else(|e| e.into_inner()).push(locked);
                }),
            )
            .expect("the double supports subscriptions");

        wm.fire_lock_changed(true);
        wm.fire_lock_changed(false);

        assert_eq!(
            *got.lock().unwrap_or_else(|e| e.into_inner()),
            vec![true, false]
        );
        drop(handle);
    }
}
