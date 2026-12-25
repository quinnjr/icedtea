//! The `org.icedtea.Session` zbus service.
//!
//! Registered exactly like `clipboard/src/service.rs::spawn`: `serve_at(...)`
//! while connecting to the session bus, and `request_name(...)` once connected.
//! Every method answers from a trait seam ([`Logind`] for lock/power, [`WmClient`]
//! for the compositor's lock state), so the whole surface is
//! unit-testable with `RecordingLogind`/`RecordingWm` and no bus.
//!
//! A method never panics on a foreign (D-Bus dispatch) thread: the logind
//! methods propagate their `io::Error` as an error of their own, so the
//! caller's `call_method` sees a D-Bus error reply (and the CLI exits
//! non-zero), and the compositor seam already collapses every failure to
//! `false`.
//!
//! One thread serves all calls, so none of the work is done on it ([`aside`]): a lock is
//! taken while logind, the compositor or the bus lets another call wait.

use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use icedtea_bus::{Connection, answered};
use icedtea_contract::Expiry;
use icedtea_registry::bus;
use zbus::OwnedVariant;
use zbus::interface;
use zbus::message::{Header, Message};
use zbus::names::ErrorName;

use crate::logind::{Logind, PowerAction};
use crate::wm_client::{LockState, WmClient};

/// How long `Lock()` waits for the compositor to confirm the session actually
/// locked before replying with an error. `Session.Lock` only *sets*
/// `LockedHint` and emits the signal that spawns the locker; without a
/// confirmation a missing/denied `locker_command` would otherwise reply
/// success while the screen stays unlocked (the CLI would exit 0). Generous
/// enough for a healthy compositor to take the lock, short enough not to wedge
/// the caller.
const LOCK_CONFIRM_BUDGET: Duration = Duration::from_secs(2);
/// How long somebody else has to lock when it is asked for and there is nothing here to do it.
const OTHERS_LOCK: Duration = Duration::from_millis(500);
/// How often [`SessionInterface::confirm_locked`] re-checks the compositor.
const LOCK_CONFIRM_POLL: Duration = Duration::from_millis(50);

/// The name of the error that says that logind has the request, and is silent. It is ours alone:
/// the bus itself says `NoReply` when whoever was asked is gone.
pub const NO_ANSWER: &str = "org.icedtea.Session.Error.NoAnswer";

/// How a request for a power action fails.
#[derive(Debug)]
pub enum PowerError {
    /// It may still happen: see [`NO_ANSWER`].
    NoAnswer(String),
    /// It does not happen.
    Over(zbus::fdo::Error),
}

impl From<zbus::fdo::Error> for PowerError {
    fn from(err: zbus::fdo::Error) -> Self {
        Self::Over(err)
    }
}

impl zbus::DBusError for PowerError {
    fn create_reply(&self, call: &Header<'_>) -> zbus::Result<Message> {
        match self {
            Self::NoAnswer(what) => Message::error(call, NO_ANSWER).build(what),
            Self::Over(err) => err.create_reply(call),
        }
    }

    fn name(&self) -> ErrorName<'_> {
        match self {
            Self::NoAnswer(_) => ErrorName::from_static_str_unchecked(NO_ANSWER),
            Self::Over(err) => err.name(),
        }
    }

    fn description(&self) -> Option<&str> {
        match self {
            Self::NoAnswer(what) => Some(what),
            Self::Over(err) => err.description(),
        }
    }
}

/// Outcome of [`SessionInterface::confirm_locked`]. Distinguishes a compositor
/// that answered "not yet locked" from one that could not be reached at all, so
/// `Lock()` reports the cause it actually observed rather than always blaming a
/// slow locker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockConfirm {
    /// The compositor confirmed the session locked.
    Confirmed,
    /// The compositor answered unlocked for as long as a lock could come.
    TimedOut,
    /// The compositor could not be reached; no amount of polling would help.
    Unreachable,
}

/// Pure same-UID policy for the mutation gate: a caller may drive
/// `Lock`/`Suspend`/`Hibernate`/`PowerOff`/`Reboot` only when its UID
/// equals this process's own. Extracted so the policy itself (`==`, nothing
/// subtler) is unit-testable without a bus.
///
/// Mirrors `compositor/src/dbus.rs`'s `sender_uid_allowed` deliberately: a
/// sandboxed same-user app reaches the session bus, so a session-bus peer is
/// not automatically trustworthy and the compositor's own gate is the one this
/// daemon's mutating surface has to match.
pub fn sender_uid_allowed(caller_uid: u32, own_uid: u32) -> bool {
    caller_uid == own_uid
}

/// This process's own effective UID, parsed from `/proc/self/status`'s `Uid:`
/// line (real, effective, saved, fs: the second field). Dependency-free, the
/// same source the compositor's gate reads.
fn current_uid() -> Option<u32> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|rest| rest.split_whitespace().nth(1))
        .and_then(|uid| uid.parse().ok())
}

/// Resolves a caller's UID and this process's own UID for the mutation gate.
/// A seam so the fail-closed policy is testable with an injected foreign UID,
/// which a real private bus cannot produce.
trait CallerAuth: Send + Sync {
    /// The UID behind one D-Bus sender unique name, or `None` if it cannot be
    /// resolved (callers treat that as denied).
    fn caller_uid(&self, sender: &str) -> Option<u32>;
    /// This process's own UID, or `None` if it cannot be read (denied).
    fn own_uid(&self) -> Option<u32>;
}

/// The production [`CallerAuth`]: resolves the sender through
/// `org.freedesktop.DBus.GetConnectionCredentials` on the same bus the service
/// is registered on.
///
/// A fresh connection per lookup, deliberately (mirroring the compositor's
/// `caller_uid`): issuing the lookup on the dispatch connection from inside its
/// own method handler risks stalling that connection's executor, while a
/// short-lived second connection only ever blocks this handler thread. These
/// calls are user-initiated and rare, so one extra connection setup each is
/// negligible.
struct BusCallerAuth {
    /// `Some(address)` for an explicitly-addressed bus (tests, `spawn_on_bus`);
    /// `None` follows the ambient session bus (`spawn`).
    address: Option<String>,
}

impl BusCallerAuth {
    /// Resolve callers on the ambient session bus.
    fn ambient() -> Self {
        Self { address: None }
    }

    /// Resolve callers on the bus at `address`.
    fn at(address: &str) -> Self {
        Self {
            address: Some(address.to_string()),
        }
    }

    /// Open a short-lived connection to resolve a caller's credentials.
    fn open(&self) -> zbus::Result<Connection> {
        let bus = match &self.address {
            Some(address) => zbus::connection::Builder::address(address.as_str()),
            None => zbus::connection::Builder::session(),
        };
        bus::connect_shared(bus, bus::PATIENCE)
    }
}

impl CallerAuth for BusCallerAuth {
    fn caller_uid(&self, sender: &str) -> Option<u32> {
        let reply = self.open().and_then(|conn| {
            conn.call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "GetConnectionCredentials",
                &(sender,),
            )
        });
        let reply = reply
            .inspect_err(|err| {
                let is_timeout = bus::is_timeout(err);
                tracing::error!(%err, is_timeout, sender, "the bus does not say who calls");
            })
            .ok()?;
        let creds: HashMap<String, OwnedVariant> = reply.body().deserialize().ok()?;
        creds.get("UnixUserID").and_then(|v| u32::try_from(v).ok())
    }

    fn own_uid(&self) -> Option<u32> {
        current_uid()
    }
}

/// The `org.icedtea.Session` bus name.
pub const SESSION_BUS_NAME: &str = "org.icedtea.Session";
/// The `org.icedtea.Session` object path.
pub const SESSION_PATH: &str = "/org/icedtea/Session";
/// The `org.icedtea.Session` interface name, for clients (the CLI) that call
/// its methods.
pub const SESSION_IFACE: &str = "org.icedtea.Session";

/// A shared [`Logind`] seam.
pub type SharedLogind = Arc<dyn Logind + Send + Sync>;
/// A shared [`WmClient`] seam.
pub type SharedWm = Arc<dyn WmClient + Send + Sync>;

/// What `work` comes to, on a thread of its own.
async fn aside<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> zbus::fdo::Result<T> {
    let (done, answer) = async_channel::bounded(1);
    let failed = |err: &dyn std::fmt::Display| {
        tracing::error!(%err, "cannot do what org.icedtea.Session was asked for");
        zbus::fdo::Error::Failed(err.to_string())
    };
    std::thread::Builder::new()
        .name("icedtea-session-call".to_string())
        .spawn(move || {
            // Whoever asked may be gone.
            let _ = done.send_blocking(work());
        })
        .map_err(|err| failed(&err))?;
    answer.recv().await.map_err(|err| failed(&err))
}

/// The `org.icedtea.Session` interface object.
#[derive(Clone)]
pub struct SessionInterface {
    logind: SharedLogind,
    wm: SharedWm,
    /// How long [`SessionInterface::lock`] waits for confirmation; a field so
    /// tests can shorten it.
    lock_confirm_budget: Duration,
    /// Resolves the calling sender's UID for the mutation gate.
    auth: Arc<dyn CallerAuth>,
    /// Held by the power action that is under way: there is one at a time.
    power: Arc<async_lock::Mutex<()>>,
    looks: Arc<Looks>,
}

/// The questions whether the screen is locked. The compositor is asked one at a time, however
/// many there are: anyone may ask.
#[derive(Default)]
struct Looks {
    asked: AtomicU64,
    /// What it said last, and how many had asked before it was asked that.
    answered: async_lock::Mutex<(u64, bool)>,
}

impl SessionInterface {
    /// Build the interface from its two trait seams, gating mutations on the
    /// ambient session bus.
    pub fn new(logind: SharedLogind, wm: SharedWm) -> Self {
        Self::with_auth(logind, wm, Arc::new(BusCallerAuth::ambient()))
    }

    /// [`Self::new`] with an injected credential resolver, so the fail-closed
    /// gate can be tested against a foreign UID the private test bus cannot
    /// produce.
    fn with_auth(logind: SharedLogind, wm: SharedWm, auth: Arc<dyn CallerAuth>) -> Self {
        Self {
            logind,
            wm,
            lock_confirm_budget: LOCK_CONFIRM_BUDGET,
            auth,
            power: Arc::default(),
            looks: Arc::default(),
        }
    }

    /// Fail-closed same-UID gate for every mutating method. `IsLocked` is
    /// deliberately not gated: it is a read-only presence/timing oracle, and
    /// the compositor's own `SessionLockChanged` signal already broadcasts the
    /// same state to any same-user peer.
    async fn gated<E: From<zbus::fdo::Error> + Send + 'static>(
        &self,
        header: Header<'_>,
        op: impl FnOnce(&Self) -> Result<(), E> + Send + 'static,
    ) -> Result<(), E> {
        let sender = header.sender().map(ToString::to_string);
        let this = self.clone();
        let work = move || {
            this.authorize_sender(sender.as_deref())?;
            op(&this)
        };
        aside(work).await?
    }

    /// Whoever asked may have left while another one was under way, and wants it no more. So
    /// that is looked at when it is its turn, for which it needs no thread.
    async fn power(
        &self,
        action: PowerAction,
        until: Expiry,
        header: Header<'_>,
    ) -> Result<(), PowerError> {
        let one = self.power.lock_arc().await;
        let op = move |it: &Self| {
            let _one = one;
            it.op_power(action, until)
        };
        self.gated(header, op).await
    }

    /// The gate itself, split from [`Self::gated`] so it is testable without
    /// constructing a message header.
    fn authorize_sender(&self, sender: Option<&str>) -> zbus::fdo::Result<()> {
        let allowed = match sender {
            Some(sender) => match (self.auth.caller_uid(sender), self.auth.own_uid()) {
                (Some(caller), Some(own)) => sender_uid_allowed(caller, own),
                // Unresolvable sender or unreadable own UID: deny.
                _ => false,
            },
            None => false,
        };
        if allowed {
            return Ok(());
        }
        tracing::warn!(
            sender = ?sender,
            "denying org.icedtea.Session mutation from foreign-UID or unresolvable sender"
        );
        Err(zbus::fdo::Error::AccessDenied(
            "org.icedtea.Session mutations are restricted to the session owner".to_string(),
        ))
    }

    /// Poll the compositor until it reports locked, the budget elapses, or the
    /// compositor is unreachable, or there is nothing to lock with and nobody
    /// else does within [`OTHERS_LOCK`]. Delegates to
    /// [`crate::flow::poll_until_locked`]
    /// so this and the pre-sleep wait share one confirmation policy; used by
    /// [`Self::lock`] so a lock request that spawned nothing (no/denied
    /// `locker_command`) is not reported as a success, and so an unreachable
    /// compositor is reported as such without burning the whole budget on
    /// dispatch threads.
    fn confirm_locked(&self) -> LockConfirm {
        let since = Instant::now();
        match crate::flow::poll_until_locked(
            &*self.wm,
            self.lock_confirm_budget,
            LOCK_CONFIRM_POLL,
            crate::flow::UNREACHABLE_POLLS,
            || {
                since.elapsed() >= OTHERS_LOCK
                    && self.logind.why_not_locked().is_some_and(|why| why.1)
            },
        ) {
            LockState::Locked => LockConfirm::Confirmed,
            LockState::Unlocked => LockConfirm::TimedOut,
            LockState::Unreachable => LockConfirm::Unreachable,
        }
    }
}

#[interface(name = "org.icedtea.Session")]
impl SessionInterface {
    /// `Session.Lock()` on the login1 proxy, confirmed against the compositor.
    ///
    /// `Session.Lock` only sets logind's `LockedHint` and emits the signal that
    /// drives the locker-spawn funnel; it does not by itself lock the screen.
    /// A successful call is therefore not proof of a lock — a missing or
    /// refused `locker_command` leaves the session unlocked. This replies `Ok`
    /// only once the compositor confirms the lock within
    /// [`LOCK_CONFIRM_BUDGET`]; otherwise it is an error reply (the CLI exits
    /// non-zero) with an error-level log. If there is nothing to lock with, that is
    /// `NotSupported` with the text of the notice that the user has got by then. An
    /// unreachable compositor is reported distinctly and without waiting out the budget.
    async fn lock(&self, #[zbus(header)] header: Header<'_>) -> zbus::fdo::Result<()> {
        self.gated(header, Self::op_lock).await
    }

    /// `Manager.Suspend(false)`: `false` is logind's non-interactive flag (this
    /// call already comes from the authenticated session's own daemon; see
    /// `ZbusLogind`). This and the others hold `until` then: a caller from before that is
    /// refused.
    async fn suspend(
        &self,
        until: Expiry,
        #[zbus(header)] header: Header<'_>,
    ) -> Result<(), PowerError> {
        self.power(PowerAction::Suspend, until, header).await
    }

    /// `Manager.Hibernate(false)`.
    async fn hibernate(
        &self,
        until: Expiry,
        #[zbus(header)] header: Header<'_>,
    ) -> Result<(), PowerError> {
        self.power(PowerAction::Hibernate, until, header).await
    }

    /// `Manager.PowerOff(false)`.
    async fn power_off(
        &self,
        until: Expiry,
        #[zbus(header)] header: Header<'_>,
    ) -> Result<(), PowerError> {
        self.power(PowerAction::PowerOff, until, header).await
    }

    /// `Manager.Reboot(false)`.
    async fn reboot(
        &self,
        until: Expiry,
        #[zbus(header)] header: Header<'_>,
    ) -> Result<(), PowerError> {
        self.power(PowerAction::Reboot, until, header).await
    }

    /// Mirror the compositor's `IsLocked` value. Read-only, deliberately
    /// ungated (see [`Self::gated`]).
    async fn is_locked(&self) -> bool {
        let looks = &self.looks;
        let number = looks.asked.fetch_add(1, Ordering::SeqCst) + 1;
        let mut answered = looks.answered.lock().await;
        // What was asked for before this was may be older than it.
        if answered.0 < number {
            let asked = looks.asked.load(Ordering::SeqCst);
            let wm = Arc::clone(&self.wm);
            let is_locked = aside(move || wm.is_locked()).await.unwrap_or(false);
            *answered = (asked, is_locked);
        }
        answered.1
    }
}

impl SessionInterface {
    /// The `Lock` operation body, without the sender gate.
    fn op_lock(&self) -> zbus::fdo::Result<()> {
        self.logind.lock().map_err(|err| not_done("lock", &err))?;
        match self.confirm_locked() {
            LockConfirm::Confirmed => Ok(()),
            LockConfirm::Unreachable => {
                tracing::error!(
                    "org.icedtea.Session.Lock: compositor unreachable; reporting failure"
                );
                Err(zbus::fdo::Error::Failed(
                    "lock failed: compositor unreachable".to_string(),
                ))
            }
            LockConfirm::TimedOut => {
                tracing::error!(
                    "org.icedtea.Session.Lock: compositor did not confirm the lock; \
                     reporting failure"
                );
                // Whoever asked has no need to tell the user as well then.
                Err(match self.logind.why_not_locked() {
                    Some((why, _)) => zbus::fdo::Error::NotSupported(why),
                    None => {
                        zbus::fdo::Error::Failed("lock failed: session did not lock".to_string())
                    }
                })
            }
        }
    }

    /// The body of the power operations, without the sender gate.
    fn op_power(&self, action: PowerAction, until: Expiry) -> Result<(), PowerError> {
        self.logind.power(action, until).map_err(|err| {
            let member = action.member();
            let what = || format!("{member} failed: {err}");
            let failed = not_done(member, &err);
            match err.kind() {
                io::ErrorKind::TimedOut => zbus::fdo::Error::TimedOut(what()).into(),
                io::ErrorKind::WouldBlock => PowerError::NoAnswer(what()),
                _ => failed.into(),
            }
        })
    }
}

/// What to answer when logind did not do `what`. The user gets to read it, so the name of its
/// error is for the log alone.
fn not_done(what: &str, err: &io::Error) -> zbus::fdo::Error {
    tracing::warn!(%err, what, "org.icedtea.Session logind call failed");
    let cause = err.get_ref().and_then(|err| err.downcast_ref());
    let Some((name, why)) = cause.and_then(answered) else {
        return zbus::fdo::Error::Failed(format!("{what} failed: {err}"));
    };
    let why = why.unwrap_or("logind does not say why");
    match name.as_str() {
        // The second is for a user who may, but not without a password, and has nobody to ask.
        "org.freedesktop.DBus.Error.AccessDenied"
        | "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired" => {
            zbus::fdo::Error::AccessDenied(why.to_string())
        }
        _ => zbus::fdo::Error::Failed(format!("{what} failed: {why}")),
    }
}

/// What became of taking `org.icedtea.Session`.
pub enum Claim {
    /// It is ours. The caller keeps the connection for the service's life.
    Ours(Connection),
    /// Another daemon like this one has it, and does all that there is to do.
    OtherDaemon,
    /// Some other program has it.
    Taken(String),
}

/// Register `org.icedtea.Session` on the ambient session bus. `Err` if the bus is
/// unavailable, or `NameTaken` if the one that had it is gone, or soon is.
///
/// Another daemon is told from any other program by its executable, which has to be
/// the very file that this process runs. The rest may be anything that the user
/// runs, and must not end the locking by taking a name.
pub fn claim(logind: SharedLogind, wm: SharedWm) -> zbus::Result<Claim> {
    // `serve_at`, not `object_server().at()`: calls that came right after the name
    // was claimed could get lost with that, and their callers wait for ever.
    let bus = zbus::connection::Builder::session()
        .serve_at(SESSION_PATH, SessionInterface::new(logind, wm));
    let conn = bus::connect(bus, bus::PATIENCE)?;
    // By default a name that is taken is waited for, and that is no error.
    let flags = zbus::fdo::RequestNameFlags::DO_NOT_QUEUE;
    match conn.request_name_with_flags(SESSION_BUS_NAME, flags) {
        Ok(_) => return Ok(Claim::Ours(conn)),
        Err(zbus::Error::NameTaken) => {}
        Err(err) => return Err(err),
    }
    let bus = conn.wait(zbus::fdo::DBusProxy::new(conn.inner()))?;
    let owner = bus.get_connection_unix_process_id(SESSION_BUS_NAME.try_into()?);
    let owner = match conn.wait(owner) {
        // It is gone again.
        Err(zbus::fdo::Error::NameHasNoOwner(_)) => return Err(zbus::Error::NameTaken),
        owner => owner?,
    };
    // An earlier try that the bus got to only after we gave up on it. It is gone soon.
    if owner == std::process::id() {
        return Err(zbus::Error::NameTaken);
    }
    let owner = executable(owner);
    let own = executable(std::process::id());
    Ok(match owner {
        owner if owner.is_some() && owner == own => Claim::OtherDaemon,
        Some(owner) => Claim::Taken(owner.display().to_string()),
        None => Claim::Taken("an unknown program".to_string()),
    })
}

/// What `pid` runs. After an update, that is the file that was there before.
fn executable(pid: u32) -> Option<std::path::PathBuf> {
    let path = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    let path = path.into_os_string().into_string().ok()?;
    let path = path.strip_suffix(" (deleted)").unwrap_or(&path);
    Some(path.into())
}

/// [`claim`] against an explicitly-addressed bus (a private test bus), so the
/// integration tests never touch the process environment to redirect the
/// session bus. The credential lookup follows the same address, so the
/// same-UID gate is exercised over the private bus too.
pub fn spawn_on_bus(logind: SharedLogind, wm: SharedWm, address: &str) -> zbus::Result<Connection> {
    let iface = SessionInterface::with_auth(logind, wm, Arc::new(BusCallerAuth::at(address)));
    let conn = icedtea_bus::connect(
        zbus::connection::Builder::address(address).serve_at(SESSION_PATH, iface),
    )?;
    conn.request_name(SESSION_BUS_NAME)?;
    Ok(conn)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io;
    use std::os::fd::OwnedFd;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    use zbus::OwnedObjectPath;
    use zbus::object_server::Interface as _;

    use super::*;
    use crate::logind::{InhibitMode, Logind, LogindCall, RecordingLogind};
    use crate::wm_client::{RecordingWm, WmCall};

    fn service(locked: bool) -> (SessionInterface, Arc<RecordingLogind>, Arc<RecordingWm>) {
        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        let wm = Arc::new(RecordingWm::new(locked));
        let iface = SessionInterface::new(logind.clone(), wm.clone());
        (iface, logind, wm)
    }

    /// A [`CallerAuth`] double: it answers with the UIDs it was built with, so
    /// the foreign-UID branch the private test bus cannot produce is testable.
    struct StubAuth {
        caller: Option<u32>,
        own: Option<u32>,
    }

    impl CallerAuth for StubAuth {
        fn caller_uid(&self, _sender: &str) -> Option<u32> {
            self.caller
        }
        fn own_uid(&self) -> Option<u32> {
            self.own
        }
    }

    fn iface_with_auth(caller: Option<u32>, own: Option<u32>) -> SessionInterface {
        SessionInterface::with_auth(
            Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1")),
            Arc::new(RecordingWm::new(false)),
            Arc::new(StubAuth { caller, own }),
        )
    }

    /// A [`WmClient`] that answers `lock_state` from a scripted queue, so a
    /// delayed lock confirmation and an unreachable compositor are drivable.
    /// Past the script it repeats `fallback`.
    struct ScriptedWm {
        states: Mutex<VecDeque<LockState>>,
        fallback: LockState,
    }

    impl ScriptedWm {
        fn new(states: impl IntoIterator<Item = LockState>) -> Self {
            Self::with_fallback(states, LockState::Unlocked)
        }

        fn with_fallback(states: impl IntoIterator<Item = LockState>, fallback: LockState) -> Self {
            Self {
                states: Mutex::new(states.into_iter().collect()),
                fallback,
            }
        }
    }

    impl WmClient for ScriptedWm {
        fn is_locked(&self) -> bool {
            self.lock_state() == LockState::Locked
        }
        fn lock_state(&self) -> LockState {
            self.states
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pop_front()
                .unwrap_or(self.fallback)
        }
    }

    fn scripted_service(states: impl IntoIterator<Item = LockState>) -> SessionInterface {
        SessionInterface::new(
            Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1")),
            Arc::new(ScriptedWm::new(states)),
        )
    }

    fn scripted_service_with_fallback(
        states: impl IntoIterator<Item = LockState>,
        fallback: LockState,
    ) -> SessionInterface {
        SessionInterface::new(
            Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1")),
            Arc::new(ScriptedWm::with_fallback(states, fallback)),
        )
    }

    /// A [`Logind`] whose every fallible operation fails, to prove the service
    /// turns a failed logind call into a D-Bus error reply rather than a
    /// success reply.
    struct FailingLogind(io::ErrorKind);

    impl Logind for FailingLogind {
        fn session_path(&self) -> OwnedObjectPath {
            OwnedObjectPath::try_from("/org/freedesktop/login1/session/c1")
                .expect("a logind session path is a valid D-Bus object path")
        }
        fn inhibit(&self, _what: &str, _why: &str, _mode: InhibitMode) -> io::Result<OwnedFd> {
            Err(io::Error::other("logind unavailable"))
        }
        fn lock(&self) -> io::Result<()> {
            Err(io::Error::other("logind unavailable"))
        }
        fn unlock(&self) -> io::Result<()> {
            Err(io::Error::other("logind unavailable"))
        }
        fn power(&self, _: PowerAction, _: Expiry) -> io::Result<()> {
            Err(self.0.into())
        }
    }

    #[test]
    fn lock_calls_logind_once_and_confirms_with_the_compositor() {
        let (iface, logind, wm) = service(true);
        iface
            .op_lock()
            .expect("recording logind succeeds and wm confirms");
        assert_eq!(logind.calls(), vec![LogindCall::Lock]);
        assert_eq!(wm.calls(), vec![WmCall::IsLocked]);
    }

    /// A `Lock()` that never reaches a confirmed locked state — no locker was
    /// spawned, or the spawn was refused — must be an error reply, so the
    /// `lock` CLI exits non-zero instead of reporting a lock that never
    /// happened.
    #[test]
    fn lock_is_an_error_reply_when_the_compositor_never_confirms() {
        let (mut iface, logind, wm) = service(false);
        iface.lock_confirm_budget = Duration::from_millis(50);
        match iface.op_lock() {
            Err(zbus::fdo::Error::Failed(message)) => {
                assert!(message.contains("lock"), "names the operation: {message}");
            }
            other => panic!("expected fdo::Error::Failed, got {other:?}"),
        }
        assert_eq!(
            logind.calls(),
            vec![LogindCall::Lock],
            "the session lock was still requested once"
        );
        assert!(wm.calls().contains(&WmCall::IsLocked));
    }

    #[test]
    fn each_power_action_calls_logind_once_while_it_is_expected() {
        for action in [
            PowerAction::Suspend,
            PowerAction::Hibernate,
            PowerAction::PowerOff,
            PowerAction::Reboot,
        ] {
            let (iface, logind, _wm) = service(false);
            let late = iface.op_power(action, Expiry::after(Duration::ZERO));
            assert!(
                matches!(late, Err(PowerError::Over(zbus::fdo::Error::TimedOut(_)))),
                "{late:?}"
            );
            assert_eq!(logind.calls(), []);
            iface
                .op_power(action, Expiry::of_now())
                .expect("recording logind succeeds");
            assert_eq!(logind.calls(), [LogindCall::Power(action)]);
        }
    }

    #[test]
    fn is_locked_mirrors_the_wm_client() {
        let (iface, _logind, _wm) = service(true);
        assert!(icedtea_bus::block_on(iface.is_locked()));

        let (iface, _logind, _wm) = service(false);
        assert!(!icedtea_bus::block_on(iface.is_locked()));
    }

    /// A failed logind operation must be an error reply, never a success
    /// reply: the caller's `call_method` then returns `Err` and the CLI exits
    /// non-zero instead of reporting a power action that never happened.
    #[test]
    fn a_failing_logind_call_is_reported_as_an_fdo_error_reply() {
        let iface = SessionInterface::new(
            Arc::new(FailingLogind(io::ErrorKind::Other)),
            Arc::new(RecordingWm::new(false)),
        );
        for (operation, result) in [
            ("lock", iface.op_lock().map_err(PowerError::Over)),
            (
                "Reboot",
                iface.op_power(PowerAction::Reboot, Expiry::of_now()),
            ),
        ] {
            match result {
                Err(PowerError::Over(zbus::fdo::Error::Failed(message))) => {
                    assert!(
                        message.contains(operation),
                        "{operation}: error reply names the operation: {message}"
                    );
                }
                other => panic!("{operation}: expected fdo::Error::Failed, got {other:?}"),
            }
        }
    }

    /// What logind says is passed on, but not the name of its error: the user reads it.
    // Mutation checks: pass on all of it; take a refusal for any other error.
    #[test]
    fn what_logind_does_not_do_is_answered_in_words() {
        let answer = |name: &'static str, why: Option<&str>| {
            let call = Message::method_call("/", "Suspend");
            let call = call.build(&()).expect("a message");
            let answer = Message::error(&call.header(), name);
            let answer = match why {
                Some(why) => answer.build(&why),
                None => answer.build(&()),
            };
            let err = zbus::Error::from(answer.expect("a message"));
            not_done("Suspend", &io::Error::other(err))
        };
        for name in [
            "org.freedesktop.DBus.Error.AccessDenied",
            "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired",
        ] {
            let refused = answer(name, Some("Permission denied"));
            assert!(
                matches!(&refused, zbus::fdo::Error::AccessDenied(why) if why == "Permission denied"),
                "{refused:?}"
            );
        }
        for (why, says) in [
            (Some("It is at it"), "Suspend failed: It is at it"),
            (None, "Suspend failed: logind does not say why"),
        ] {
            let failed = answer("org.freedesktop.login1.OperationInProgress", why);
            assert!(
                matches!(&failed, zbus::fdo::Error::Failed(why) if why == says),
                "{failed:?}"
            );
        }
    }

    /// Whoever asked has to know whether it may still happen.
    // Mutation check: take one for the other.
    #[test]
    fn a_power_action_that_failed_says_whether_it_may_still_happen() {
        let fails_as = |kind| {
            let logind = Arc::new(FailingLogind(kind));
            let iface = SessionInterface::new(logind, Arc::new(RecordingWm::new(false)));
            let failed = iface.op_power(PowerAction::Reboot, Expiry::of_now());
            failed.expect_err("it fails")
        };
        let over = fails_as(io::ErrorKind::TimedOut);
        let is_over = matches!(over, PowerError::Over(zbus::fdo::Error::TimedOut(_)));
        assert!(is_over, "{over:?}");
        let unknown = fails_as(io::ErrorKind::WouldBlock);
        assert!(matches!(unknown, PowerError::NoAnswer(_)), "{unknown:?}");
    }

    /// Pin the wire surface: every spec method is exposed under its PascalCase
    /// member, and `IsLocked` returns one bool. Generated from the live
    /// interface, so removing or renaming a method fails here rather than
    /// silently reaching no method at runtime.
    #[test]
    fn interface_exposes_every_spec_member() {
        let (iface, _logind, _wm) = service(false);
        let mut xml = String::new();
        iface.introspect_to_writer(&mut xml, 0);
        for member in [
            "Lock",
            "Suspend",
            "Hibernate",
            "PowerOff",
            "Reboot",
            "IsLocked",
        ] {
            assert!(
                xml.contains(&format!("name=\"{member}\"")),
                "missing {member}: {xml}"
            );
        }
        let is_locked = xml
            .split("<method")
            .find(|chunk| chunk.contains("name=\"IsLocked\""))
            .expect("IsLocked present in introspection XML");
        let body = &is_locked[..is_locked.find("</method>").unwrap_or(is_locked.len())];
        assert!(
            body.contains("type=\"b\"") && body.contains("direction=\"out\""),
            "IsLocked returns one bool out-arg: {body}"
        );
    }

    /// Whoever asked for it left while another power action was under way.
    // Mutation check: look who asked before it is its turn.
    #[test]
    fn a_power_action_that_nobody_waits_for_any_more_is_not_done() {
        struct Leaves(AtomicBool);
        impl CallerAuth for Leaves {
            fn caller_uid(&self, _sender: &str) -> Option<u32> {
                (!self.0.load(Ordering::SeqCst)).then_some(1000)
            }
            fn own_uid(&self) -> Option<u32> {
                Some(1000)
            }
        }
        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        let auth = Arc::new(Leaves(AtomicBool::new(false)));
        let wm = Arc::new(RecordingWm::new(false));
        let iface = SessionInterface::with_auth(logind.clone(), wm, auth.clone());
        let call = || {
            let call = zbus::Message::method_call(SESSION_PATH, "Reboot");
            let call = call.sender(":1.5");
            let call = call.build(&()).expect("a call");
            icedtea_bus::block_on(iface.reboot(Expiry::of_now(), call.header()))
        };
        call().expect("it is done");
        assert_eq!(logind.calls().len(), 1);
        let under_way = iface.power.lock_arc_blocking();
        std::thread::scope(|scope| {
            let waits = scope.spawn(call);
            std::thread::sleep(Duration::from_millis(200));
            assert!(!waits.is_finished());
            auth.0.store(true, Ordering::SeqCst);
            drop(under_way);
            let denied = waits.join().expect("it ends");
            assert!(
                matches!(
                    denied,
                    Err(PowerError::Over(zbus::fdo::Error::AccessDenied(_)))
                ),
                "{denied:?}"
            );
        });
        assert_eq!(logind.calls().len(), 1);
    }

    /// Many ask while the compositor hangs. It is asked once more for all of them, as what it was
    /// asked before they came may be older than they are.
    // Mutation checks: ask for each; tell them what the first one is told.
    #[test]
    fn all_who_ask_whether_it_is_locked_share_one_question() {
        #[derive(Default)]
        struct Hangs([AtomicBool; 2], AtomicU64);
        impl WmClient for Hangs {
            fn is_locked(&self) -> bool {
                self.1.fetch_add(1, Ordering::SeqCst);
                let is_locked = self.0[1].load(Ordering::SeqCst);
                while self.0[0].load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                is_locked
            }
        }
        let wm = Arc::new(Hangs::default());
        wm.0[0].store(true, Ordering::SeqCst);
        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        let iface = SessionInterface::new(logind, wm.clone());
        let is_soon = |what: &str, is_so: &dyn Fn() -> bool| {
            let start = Instant::now();
            while !is_so() {
                assert!(start.elapsed() < Duration::from_secs(20), "{what}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        std::thread::scope(|scope| {
            let first = scope.spawn(|| icedtea_bus::block_on(iface.is_locked()));
            is_soon("it is not asked", &|| wm.1.load(Ordering::SeqCst) == 1);
            wm.0[1].store(true, Ordering::SeqCst);
            let others =
                [(); 20].map(|()| scope.spawn(|| icedtea_bus::block_on(iface.is_locked())));
            is_soon("not all ask", &|| {
                iface.looks.asked.load(Ordering::SeqCst) == 21
            });
            wm.0[0].store(false, Ordering::SeqCst);
            assert!(!first.join().expect("an answer"));
            for other in others {
                assert!(other.join().expect("an answer"));
            }
        });
        assert_eq!(wm.1.load(Ordering::SeqCst), 2);
    }

    /// The mutation gate is a plain UID equality: same UID is allowed, any
    /// other UID is not. The D-Bus plumbing around it is exercised over a
    /// private bus by `session/tests/cli.rs`.
    #[test]
    fn sender_uid_gate_allows_only_the_same_uid() {
        assert!(sender_uid_allowed(1000, 1000));
        assert!(sender_uid_allowed(0, 0));
        assert!(!sender_uid_allowed(1000, 1001));
        assert!(!sender_uid_allowed(1001, 1000));
    }

    /// Fail-closed gate: a same-UID caller is accepted, a foreign UID is
    /// `AccessDenied`, and an unresolvable sender or own UID is denied too (a
    /// missing credential must never read as "allowed").
    #[test]
    fn the_mutation_gate_accepts_the_same_uid_and_denies_everything_else() {
        assert!(
            iface_with_auth(Some(1000), Some(1000))
                .authorize_sender(Some(":1.5"))
                .is_ok(),
            "same-UID caller must be allowed"
        );

        for (caller, own, label) in [
            (Some(1001), Some(1000), "foreign UID"),
            (None, Some(1000), "unresolvable sender"),
            (Some(1000), None, "unreadable own UID"),
        ] {
            let result = iface_with_auth(caller, own).authorize_sender(Some(":1.5"));
            assert!(
                matches!(result, Err(zbus::fdo::Error::AccessDenied(_))),
                "{label}: expected AccessDenied, got {result:?}"
            );
        }

        let no_sender = iface_with_auth(Some(1000), Some(1000)).authorize_sender(None);
        assert!(
            matches!(no_sender, Err(zbus::fdo::Error::AccessDenied(_))),
            "a header with no sender must be denied: {no_sender:?}"
        );
    }

    /// A compositor that locks only after a few polls must still confirm: the
    /// budget is not a single-shot check. `false, false, true` → `Ok`.
    #[test]
    fn lock_succeeds_on_a_delayed_compositor_confirmation() {
        let iface = scripted_service([LockState::Unlocked, LockState::Unlocked, LockState::Locked]);
        iface
            .op_lock()
            .expect("a compositor that locks after two polls must confirm");
    }

    /// Nobody waits long for a lock that cannot come. One that somebody else brings soon counts, and
    /// one that may yet come is waited for.
    // Mutation checks: wait in any case; or in none; give up at the first look.
    #[test]
    fn a_lock_without_a_locker_is_not_waited_for() {
        struct NoLocker(bool);
        impl Logind for NoLocker {
            fn session_path(&self) -> OwnedObjectPath {
                FailingLogind(io::ErrorKind::Other).session_path()
            }
            fn inhibit(&self, _: &str, _: &str, _: InhibitMode) -> io::Result<OwnedFd> {
                Err(io::ErrorKind::Other.into())
            }
            fn lock(&self) -> io::Result<()> {
                Ok(())
            }
            fn why_not_locked(&self) -> Option<(String, bool)> {
                Some(("why".to_string(), self.0))
            }
            fn unlock(&self) -> io::Result<()> {
                Ok(())
            }
            fn power(&self, _: PowerAction, _: Expiry) -> io::Result<()> {
                Ok(())
            }
        }
        use LockState::{Locked, Unlocked};
        for (is_final, states, is_locked) in [
            (true, vec![Unlocked], false),
            (true, vec![Unlocked, Unlocked, Locked], true),
            (false, vec![Unlocked, Locked], true),
        ] {
            let wm = Arc::new(ScriptedWm::new(states));
            let mut iface = SessionInterface::new(Arc::new(NoLocker(is_final)), wm);
            iface.lock_confirm_budget = Duration::from_secs(30);
            let started = Instant::now();
            match iface.op_lock() {
                Ok(()) => assert!(is_locked, "{is_final}"),
                Err(zbus::fdo::Error::NotSupported(why)) => {
                    assert!(!is_locked && why == "why", "{is_final}");
                }
                Err(err) => panic!("{is_final}: {err}"),
            }
            assert!(started.elapsed() < Duration::from_secs(3), "{is_final}");
        }
    }

    /// An unreachable compositor must end the confirmation wait at once with a
    /// distinct "compositor unreachable" error, not sleep out the budget and
    /// then misreport a slow locker. The budget is 30s, so only the
    /// short-circuit can make this return quickly.
    #[test]
    fn lock_fails_fast_when_the_compositor_is_unreachable() {
        let mut iface =
            scripted_service_with_fallback([LockState::Unreachable], LockState::Unreachable);
        iface.lock_confirm_budget = Duration::from_secs(30);
        let started = Instant::now();
        match iface.op_lock() {
            Err(zbus::fdo::Error::Failed(message)) => {
                assert!(
                    message.contains("unreachable"),
                    "names the unreachable compositor: {message}"
                );
            }
            other => panic!("expected fdo::Error::Failed, got {other:?}"),
        }
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "an unreachable compositor must short-circuit, not burn the budget"
        );
    }
}
