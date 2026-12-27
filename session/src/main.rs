//! `icedtea-session` — the logind session/seat daemon and its CLI.
//!
//! With no argument it boots the daemon: it resolves this login session, opens the
//! session bus, registers `org.icedtea.Session` or leaves if another one has, arms
//! the logind signal/inhibitor flow, and (when `lock_idle_timeout_ms` is set)
//! starts the `ext_idle_notifier_v1` idle→lock client. With a subcommand
//! (`lock`, `suspend`, `hibernate`, `poweroff`, `reboot`, `logout`) it is a
//! thin CLI that calls the matching `org.icedtea.Session` method, or for
//! `logout` the compositor's `Quit`, over the session bus and exits — non-zero
//! when no daemon is there, never a panic.

use std::fs::{File, TryLockError};
use std::io::{Read as _, Seek as _, Write as _};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use icedtea_bus::answered;
use icedtea_contract::{
    COMPOSITOR_BUS_NAME, COMPOSITOR_IFACE, COMPOSITOR_PATH, Expiry, POWER_REQUEST_LASTS,
    SESSION_CLI_ANSWER, SESSION_CLI_EARLIER, SESSION_CLI_GAVE_UP, SESSION_CLI_NO_ANSWER,
};
use icedtea_registry::{RegistryError, bus};
use icedtea_registry_schema::power::{self, Policy};
use icedtea_session::flow::{LOCKING, LockFlow};
use icedtea_session::idle;
use icedtea_session::logind::{self, Logind, ZbusLogind, resolve_session};
use icedtea_session::notice::{self, Trouble, Undone};
use icedtea_session::service::{
    self, Claim, SESSION_BUS_NAME, SESSION_IFACE, SESSION_PATH, SharedLogind, SharedWm,
};
use icedtea_session::wm_client::{WmClient as _, ZbusWmClient};

fn main() -> ExitCode {
    // Install the subscriber before anything else, including the CLI path:
    // every safety `warn!`/`error!` (releasing sleep unlocked, startup
    // failures) and the CLI's only error output goes through `tracing`, and
    // without this they are silently dropped. Same posture as `shell`'s
    // `main`.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let arg = std::env::args().nth(1);
    match arg.as_deref() {
        None => run_daemon(),
        Some(subcommand) => match parse_subcommand(subcommand) {
            Some(member) => call_session(member),
            None => {
                eprintln!("icedtea-session: unknown subcommand `{subcommand}`");
                ExitCode::FAILURE
            }
        },
    }
}

/// Map a CLI subcommand to its wire member, of `org.icedtea.Session` or the
/// compositor. `None` for anything that neither names.
fn parse_subcommand(subcommand: &str) -> Option<&'static str> {
    Some(match subcommand {
        "lock" => "Lock",
        "suspend" => "Suspend",
        "hibernate" => "Hibernate",
        "poweroff" => "PowerOff",
        "reboot" => "Reboot",
        "logout" => "Quit",
        _ => return None,
    })
}

/// The CLI: one method call, then exit. Every failure — no bus, no daemon, a
/// rejected call — is a non-zero exit and a log line, never a panic. The
/// method's reply (if any) is ignored; the side effect is the point.
fn call_session(member: &'static str) -> ExitCode {
    // Held for as long as this one waits. The daemon would do a second request after the first,
    // and lock or suspend again when the user is back by then.
    let waits = match only_one(member) {
        Ok(waits) => Some(waits),
        Err(TryLockError::WouldBlock) => {
            tracing::error!(member, "an earlier request still waits for its answer");
            return answer_with(SESSION_CLI_EARLIER, "", || {});
        }
        // Better two than none.
        Err(TryLockError::Error(err)) => {
            tracing::warn!(%err, "cannot tell whether an earlier request still waits");
            None
        }
    };
    match member {
        "Lock" => lock(waits),
        _ => end_session(member, waits),
    }
}

/// Any request but one for a lock. It holds until its [`Expiry`], which whoever carries it out
/// looks at, so there is nothing to take back here. The session itself is the compositor's to
/// end, which is asked without the daemon in between.
///
/// By whatever way it was asked for, the user is told here if it is not done. A logout may be lost
/// with the compositor that was asked, and whoever asked along with it, or once it was answered.
/// Then the daemon tells the user: see [`look_for_logout`].
fn end_session(member: &'static str, waits: Option<File>) -> ExitCode {
    let until = Expiry::of_now();
    let is_logout = member == "Quit";
    let whom = match is_logout {
        true => (COMPOSITOR_BUS_NAME, COMPOSITOR_PATH, COMPOSITOR_IFACE),
        false => SESSION,
    };
    let word = waits.as_ref().filter(|_| is_logout);
    let answer = match ask(whom, member, Some(until), word) {
        Ok(answer) => answer.recv_timeout(POWER_REQUEST_LASTS + GRACE),
        Err(err) => Ok(Err(err.into())),
    };
    let forget = || {
        if let Some(word) = word {
            let _ = word.set_len(0);
        }
    };
    let is_gone = matches!(&answer, Ok(Err(err))
        if answered(err).is_some_and(|(name, _)| name == "org.freedesktop.DBus.Error.NoReply"));
    if is_logout && is_gone {
        if !goes_on() {
            return ExitCode::SUCCESS;
        }
        tracing::error!("the compositor has crashed with the logout");
        return answer_with(SESSION_CLI_NO_ANSWER, "", || {
            if tell_of_crash() {
                forget();
            }
        });
    }
    if !matches!(answer, Ok(Ok(()))) {
        forget();
    }
    drop(waits);
    // Who hung until then does not do it any more when it goes on.
    let undone = match answer {
        Ok(Ok(())) => return ExitCode::SUCCESS,
        Ok(Err(err)) => {
            tracing::error!(%err, member, "no success");
            match answered(&err) {
                Some((name, _)) => match name.as_str() {
                    "org.freedesktop.DBus.Error.TimedOut" => Undone::GivenUp,
                    // The daemon has ended. It may have passed it on before.
                    service::NO_ANSWER | "org.freedesktop.DBus.Error.NoReply" => Undone::Unknown,
                    _ => Undone::Failed(reason(&err)),
                },
                None => Undone::Failed(reason(&err)),
            }
        }
        Err(_) => {
            tracing::error!(member, "no answer in time; given up");
            Undone::GivenUp
        }
    };
    let (code, why) = match &undone {
        Undone::GivenUp => (SESSION_CLI_GAVE_UP, String::new()),
        Undone::Unknown => (SESSION_CLI_NO_ANSWER, String::new()),
        Undone::Failed(why) => (FAILED, why.clone()),
    };
    answer_with(code, &why, || {
        if let Err(err) = notice::tell_undone(member, undone) {
            tracing::error!(%err, "cannot tell the user");
        }
    })
}

/// Tell the user of a logout that a crash took, once there is somebody to show it. Returns whether
/// that was so in time. If not, the daemon goes on trying.
fn tell_of_crash() -> bool {
    let start = Instant::now();
    loop {
        match notice::tell_undone_until_seen("Quit", crashed()) {
            Ok(()) => return true,
            Err(err) if start.elapsed() > UNDECIDED => {
                tracing::error!(%err, "cannot tell the user");
                return false;
            }
            Err(_) => std::thread::sleep(Duration::from_millis(500)),
        }
    }
}

fn crashed() -> Undone {
    let why = "The desktop crashed, and was started again. Ask again if you still want it.";
    Undone::Failed(why.to_string())
}

/// The connection that has `name`, if there is one. No other one ever has the same.
fn owner_of(bus: &icedtea_bus::Connection, name: &str) -> zbus::Result<Option<String>> {
    let dbus = Some("org.freedesktop.DBus");
    match bus.call_method(dbus, "/org/freedesktop/DBus", dbus, "GetNameOwner", &name) {
        Ok(owner) => Ok(Some(owner.body().deserialize()?)),
        Err(err)
            if answered(&err)
                .is_some_and(|(name, _)| name == "org.freedesktop.DBus.Error.NameHasNoOwner") =>
        {
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

/// What a request that failed exits with.
const FAILED: u8 = 1;

/// Tell the menu, if it is that which asked, how this exits and why: see [`SESSION_CLI_ANSWER`].
/// Only then `tell` the user, which may take long. The menu may be gone by now, and the user is
/// still to get the notice.
fn answer_with(code: u8, why: &str, tell: impl FnOnce()) -> ExitCode {
    let why = why.replace('\n', " ");
    let _ = writeln!(std::io::stderr(), "{SESSION_CLI_ANSWER}{code} {why}");
    tell();
    ExitCode::from(code)
}

/// Why a request failed, for the user.
fn reason(err: &zbus::Error) -> String {
    match answered(err) {
        Some((name, why)) => match (name.as_str(), why) {
            ("org.freedesktop.DBus.Error.ServiceUnknown", _) => {
                "Nobody is there to do it.".to_string()
            }
            ("org.freedesktop.DBus.Error.AccessDenied", _) => "Not allowed.".to_string(),
            (_, Some(why)) => why.to_string(),
            (name, None) => name.to_string(),
        },
        None => err.to_string(),
    }
}

/// Whether the session goes on after the compositor has ended: it has crashed, and is started
/// again. So it is as well if nobody can say for long. systemd knows, and says so long before there
/// is another one: that waits for what the crashed one has left behind.
///
/// At a logout the target ends as soon as the compositor has, so nobody waits for this.
fn goes_on() -> bool {
    const SYSTEMD: &str = "org.freedesktop.systemd1";
    const TARGET: &str = "/org/freedesktop/systemd1/unit/icedtea_2dsession_2etarget";
    const COMPOSITOR: &str = "/org/freedesktop/systemd1/unit/icedtea_2dcompositor_2eservice";
    let bus = zbus::connection::Builder::session();
    let Ok(bus) = bus::connect_shared(bus, Duration::from_secs(1)) else {
        return false;
    };
    let get = |path: &str, iface: &str, property: &str| -> zbus::Result<String> {
        let what = (format!("{SYSTEMD}.{iface}"), property);
        let properties = Some("org.freedesktop.DBus.Properties");
        let value = bus.call_method(Some(SYSTEMD), path, properties, "Get", &what)?;
        let value: zbus::OwnedVariant = value.body().deserialize()?;
        String::try_from(value)
    };
    let look = || -> zbus::Result<Option<bool>> {
        if get(TARGET, "Unit", "ActiveState")? != "active" {
            return Ok(Some(false));
        }
        // It is that of the crash until there is another one, which has the name soon.
        let has_failed = get(COMPOSITOR, "Service", "Result")? != "success";
        let is_another = owner_of(&bus, COMPOSITOR_BUS_NAME)?.is_some();
        Ok((has_failed || is_another).then_some(true))
    };
    let start = Instant::now();
    while start.elapsed() < UNDECIDED {
        std::thread::sleep(Duration::from_millis(50));
        match look() {
            Ok(Some(goes_on)) => return goes_on,
            Ok(None) => {}
            Err(err) if bus::is_timeout(&err) => {}
            // The bus has ended with the session, or nothing here starts a compositor again.
            Err(_) => return false,
        }
    }
    true
}

/// Tell the user of a logout that the compositor has crashed with. Whoever asks for one leaves word
/// of when that was and which compositor was asked, and tells the user as long as it is there. But
/// the menu goes with the panel, which goes with the compositor, and one that has its answer does
/// not wait for what comes of it. If there is another compositor by now, the logout did not happen.
///
/// Each time that there may be one, and without waiting for that.
fn look_for_logout() {
    static ASKED: AtomicU32 = AtomicU32::new(0);
    if ASKED.fetch_add(1, Ordering::SeqCst) > 0 {
        // The look under way is followed by another one.
        return;
    }
    let look = || {
        loop {
            let asked = ASKED.load(Ordering::SeqCst);
            if let Err(err) = tell_of_logout() {
                tracing::error!(%err, "cannot see whether a logout was lost");
            }
            let over = ASKED.compare_exchange(asked, 0, Ordering::SeqCst, Ordering::SeqCst);
            if over.is_ok() {
                return;
            }
        }
    };
    let name = "icedtea-session-logout".to_string();
    if let Err(err) = std::thread::Builder::new().name(name).spawn(look) {
        ASKED.store(0, Ordering::SeqCst);
        tracing::error!(%err, "the user will not know of a lost logout");
    }
}

/// Until the word is too old to matter.
fn tell_of_logout() -> std::io::Result<()> {
    let word = || -> std::io::Result<_> {
        let file = open_word("Quit")?;
        // Whoever asked has it for as long as they see to it themselves. Shared, by which a new
        // request can tell us from them.
        file.lock_shared()?;
        let word = read_word(&file);
        if word.is_none() {
            file.set_len(0)?;
        }
        Ok((file, word))
    };
    let tell = |asked: &str| -> zbus::Result<bool> {
        let bus = zbus::connection::Builder::session();
        let bus = bus::connect_shared(bus, Duration::from_secs(1))?;
        let now = owner_of(&bus, COMPOSITOR_BUS_NAME)?;
        let is_lost = now.is_some_and(|now| now != asked);
        if is_lost {
            notice::tell_undone_until_seen("Quit", crashed())?;
        }
        Ok(is_lost)
    };
    // A new request waits for as long as it is taken here, which is not longer than it takes to
    // read it.
    loop {
        let (_, Some(was)) = word()? else {
            return Ok(());
        };
        match tell(&was.1) {
            Ok(true) => {
                let (file, now) = word()?;
                if now == Some(was) {
                    file.set_len(0)?;
                }
                return Ok(());
            }
            Ok(false) => return Ok(()),
            Err(err) => tracing::warn!(%err, "cannot tell of a lost logout; trying again"),
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}

/// When a logout was asked for, and of which compositor, if that still matters.
fn read_word(mut file: &File) -> Option<(u64, String)> {
    let mut word = String::new();
    file.rewind().ok()?;
    file.read_to_string(&mut word).ok()?;
    let (asked_at, compositor) = word.split_once(' ')?;
    let asked_at = asked_at.parse().ok()?;
    let age = uptime().checked_sub(asked_at)?;
    (age < LOGOUT_MATTERS.as_secs()).then(|| (asked_at, compositor.to_string()))
}

/// How long after a logout was asked for a crash is one that took it.
const LOGOUT_MATTERS: Duration = Duration::from_secs(120);

/// How many seconds the machine runs, asleep or not. It is the same for all processes.
fn uptime() -> u64 {
    let now = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
    u64::try_from(now.tv_sec).unwrap_or(0)
}

/// How long the session may be there without a compositor before nobody can say what becomes of
/// it. A compositor that is stopped has 10 s for that, and is started again 1 s after.
const UNDECIDED: Duration = Duration::from_secs(15);

/// Have the session locked. The request stays until there is an answer, or the daemon is gone:
/// it does no harm when it comes late. Whatever becomes of it, the user is told if the session
/// is not locked by then.
fn lock(waits: Option<File>) -> ExitCode {
    let screen = Arc::new(Screen::default());
    let result = wait_for_lock(&screen);
    // From here on another request is a new one.
    drop(waits);
    // Somebody else may have locked.
    match result {
        Err(err) if !screen.is_locked() => {
            tracing::error!(%err, "org.icedtea.Session call failed");
            // Then the daemon has told the user, and more precisely.
            let is_told = answered(&err)
                .is_some_and(|(name, _)| name == "org.freedesktop.DBus.Error.NotSupported");
            answer_with(FAILED, &reason(&err), || {
                settle_notice(!is_told, || is_told || screen.is_locked());
            })
        }
        // There may be a notice to take away.
        _ => answer_with(0, "", || settle_notice(false, || true)),
    }
}

fn wait_for_lock(screen: &Arc<Screen>) -> zbus::Result<()> {
    let answer = ask(SESSION, "Lock", None, None)?;
    let mut wait = ANSWER;
    loop {
        match answer.recv_timeout(wait) {
            Ok(result) => return result,
            Err(RecvTimeoutError::Disconnected) => {
                return Err(zbus::Error::Failure("the call was given up".to_string()));
            }
            // Somebody else may have locked, or the daemon did and hangs since. It does not
            // lock again once we have left.
            Err(RecvTimeoutError::Timeout) if screen.is_locked() => return Ok(()),
            Err(RecvTimeoutError::Timeout) => {}
        }
        if wait == ANSWER {
            tracing::error!("no answer from the session daemon yet; waiting for it");
            eprintln!("The screen is not known to be locked. It may still lock.");
            let screen = Arc::clone(screen);
            settle_notice_aside(true, move || screen.is_locked());
        }
        wait = LOOK;
    }
}

/// What a request for a lock knows of the screen.
#[derive(Default)]
struct Screen(Mutex<Option<ZbusWmClient>>);

impl Screen {
    fn is_locked(&self) -> bool {
        let mut wm = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if wm.is_none() {
            *wm = ZbusWmClient::new().ok();
        }
        wm.as_ref().is_some_and(|wm| wm.is_locked())
    }
}

/// See [`notice::settle`].
fn settle_notice(asked: bool, is_locked: impl FnOnce() -> bool) {
    if let Err(err) = notice::settle(asked, is_locked) {
        tracing::error!(%err, "the user may not know whether it is locked");
    }
}

/// The same for who cannot wait for a notification daemon that may hang.
fn settle_notice_aside(asked: bool, is_locked: impl FnOnce() -> bool + Send + 'static) {
    let name = "icedtea-session-settle".to_string();
    let settle = move || settle_notice(asked, is_locked);
    if let Err(err) = std::thread::Builder::new().name(name).spawn(settle) {
        tracing::error!(%err, "the user may not know whether it is locked");
    }
}

/// How long the daemon has for an answer before the user is told. It says after 2 s that it did
/// not lock, and the user may be about to leave.
const ANSWER: Duration = Duration::from_secs(5);

/// How often to look whether it is locked after that.
const LOOK: Duration = Duration::from_secs(1);

/// How long the answer to a request that is over takes to get here.
const GRACE: Duration = Duration::from_secs(2);

/// The file by which a request knows that it is the only one of its kind that waits. The kernel
/// lets go of it when we end, however that comes.
///
/// The daemon that reads it only shares it, and is no request: that is waited for.
fn only_one(member: &str) -> Result<File, TryLockError> {
    let file = open_word(member).map_err(TryLockError::Error)?;
    loop {
        match file.try_lock() {
            Err(TryLockError::WouldBlock) => {}
            done => return done.map(|()| file),
        }
        file.try_lock_shared()?;
        file.unlock().map_err(TryLockError::Error)?;
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn open_word(member: &str) -> std::io::Result<File> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .ok_or_else(|| std::io::Error::other("no XDG_RUNTIME_DIR"))?;
    let path = std::path::Path::new(&dir).join(format!("icedtea-session-{member}.lock"));
    let mut file = File::options();
    file.create(true).read(true).append(true).open(path)
}

/// Who is asked: a name on the bus, an object there, and its interface.
type Whom = (&'static str, &'static str, &'static str);

const SESSION: Whom = (SESSION_BUS_NAME, SESSION_PATH, SESSION_IFACE);

/// Call `member`. The answer comes from the receiver, however long it takes, and also if it is
/// the bus that hangs. Before the call, the `word` of it says who is asked: see
/// [`look_for_logout`].
fn ask(
    (name, path, iface): Whom,
    member: &'static str,
    until: Option<Expiry>,
    word: Option<&File>,
) -> std::io::Result<Receiver<zbus::Result<()>>> {
    let warn = |err: &std::io::Error| tracing::warn!(%err, "no word of the logout for the daemon");
    let word = word.and_then(|word| word.try_clone().inspect_err(warn).ok());
    let (answered, answer) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("icedtea-session-ask".to_string())
        .spawn(move || {
            let conn = bus::connect_shared(zbus::connection::Builder::session(), Duration::MAX);
            let iface = Some(iface);
            let result = conn.and_then(|conn| {
                let mut name = name.to_string();
                // Not once it is given up.
                if let Some(mut word) = word
                    && until.is_some_and(|until| until.left().is_some())
                    && let Ok(Some(owner)) = owner_of(&conn, &name)
                {
                    let is_empty = word.set_len(0);
                    let is_left = is_empty.and_then(|()| write!(word, "{} {owner}", uptime()));
                    // It goes ahead all the same.
                    let _ = is_left.inspect_err(warn);
                    name = owner;
                }
                let name = Some(name.as_str());
                match until {
                    Some(until) => conn.call_method(name, path, iface, member, &until),
                    None => conn.call_method(name, path, iface, member, &()),
                }
            });
            let _ = answered.send(result.map(|_| ()));
        })?;
    Ok(answer)
}

/// Boot the daemon: resolve this login session, open the buses, register
/// `org.icedtea.Session`, and only then, as no more than one daemon may do so, arm
/// the idle-lock client and the compositor lock-change cross-check, then join the supervised logind signal thread.
/// That thread runs for the daemon's lifetime and only returns if it panicked,
/// so this returns `FAILURE` and lets systemd's `Restart=always` recover the
/// service rather than keep running with a dead lock funnel.
fn run_daemon() -> ExitCode {
    tracing::info!("icedtea-session starting");

    let xdg_session_id = std::env::var("XDG_SESSION_ID").ok();
    let logind = match ZbusLogind::connect(xdg_session_id.as_deref(), std::process::id()) {
        Ok(logind) => logind,
        Err(err) if logind::is_login_gone(&err) => {
            tracing::error!(%err, "no login session to lock; the desktop ends");
            return ExitCode::from(logind::LOGIN_GONE);
        }
        Err(err) => {
            tracing::error!(%err, "could not resolve this logind session; exiting");
            return ExitCode::FAILURE;
        }
    };
    let session_path = logind.session_path();

    let wm = match ZbusWmClient::new() {
        Ok(wm) => wm,
        Err(err) => {
            tracing::error!(%err, "session bus unavailable; exiting");
            return ExitCode::FAILURE;
        }
    };

    let logind_conn = logind.connection();
    let logind: SharedLogind = Arc::new(logind);
    let wm: SharedWm = Arc::new(wm);

    let flow = Arc::new(LockFlow::without_policy(logind, Arc::clone(&wm)));
    // Before anyone can ask us for a lock, which comes back as a signal. It is kept
    // until the rest is ready.
    let events: logind::SharedLogindEvents = flow.clone();
    let resolve =
        move |bus: &_| resolve_session(bus, xdg_session_id.as_deref(), std::process::id());
    let (signal, start) = match logind::spawn_signal_loop(session_path, resolve, events) {
        Ok(spawned) => spawned,
        Err(err) => {
            tracing::error!(%err, "could not spawn the logind signal thread; exiting");
            return ExitCode::FAILURE;
        }
    };
    // Before anything that locks: two daemons would each start a locker.
    let claim = || service::claim(flow.logind(), Arc::clone(&wm));
    let service = match ask_for_name(claim, CLAIM_BUDGET) {
        Ok(Claim::OtherDaemon) => return leave(),
        claim => claim,
    };

    // Arm the power-key block inhibitor and the sleep delay inhibitor, then have
    // logind's signals drive them (and the locker funnel).
    flow.arm();
    flow.adopt_lockers();
    match notice::notifier() {
        Ok(tell) => flow.tell_user_with(tell),
        Err(err) => tracing::error!(%err, "the user will not be told when locking fails"),
    }
    drop(start);

    // Idle→lock rides the same `LockFlow` funnel as lock-before-sleep, so an
    // idle timeout and an imminent suspend cannot spawn two lockers. It connects
    // once there is a timeout (spec Decision 7).
    let idle = match idle::spawn(Arc::clone(&flow), None) {
        Ok(idle) => idle,
        Err(err) => {
            tracing::error!(%err, "could not start the idle-lock client; exiting");
            return ExitCode::FAILURE;
        }
    };
    if let Err(err) = follow_policy(Arc::clone(&flow), idle) {
        tracing::error!(%err, "could not follow the power policy; exiting");
        return ExitCode::FAILURE;
    }

    // Cross-check logind's `Lock`/`Unlock` funnel against the compositor's own
    // authoritative lock state: a `SessionLockChanged(false)` that is not one
    // of our own unlock echoes means the Wayland session unlocked externally,
    // so a still-running locker must be killed. The logind funnel remains the
    // primary driver; this subscription is additional. The subscription thread
    // is daemon-lifetime, so its handle is deliberately dropped (detached).
    let look_flow = Arc::clone(&flow);
    let lock_flow = Arc::clone(&flow);
    let seen = Arc::clone(&wm);
    // A request that told the user that it is not locked may have ended long ago.
    let settle = move || {
        let wm = Arc::clone(&seen);
        settle_notice_aside(false, move || wm.is_locked());
    };
    let settle_on_change = settle.clone();
    let look = Box::new(move |screen| {
        look_flow.on_lock_screen(screen);
        settle();
        look_for_logout();
    });
    let on_change = Box::new(move |locked| {
        lock_flow.on_session_lock_changed(locked);
        settle_on_change();
        look_for_logout();
    });
    match wm.subscribe_lock_changed(look, on_change) {
        Ok(_subscription) => tracing::debug!("compositor SessionLockChanged subscription armed"),
        Err(err) => tracing::warn!(
            %err,
            "could not subscribe to the compositor's SessionLockChanged; the external-unlock \
             cross-check is off this session"
        ),
    }

    // A locked session needs a locker, whoever locked it and whichever process
    // was restarted since, this one included.
    if let Err(err) = flow.keep_locked() {
        tracing::error!(%err, "could not start the thread that keeps a locker running; exiting");
        return ExitCode::FAILURE;
    }

    let watched = Arc::clone(&flow);
    let watch = move || end_with(&logind_conn, &watched, "logind");
    let name = "icedtea-session-logind-watch".to_string();
    if let Err(err) = std::thread::Builder::new().name(name).spawn(watch) {
        tracing::error!(%err, "could not watch the connection to logind; exiting");
        return ExitCode::FAILURE;
    }

    if let Err(err) = serve(service, flow, wm) {
        tracing::error!(%err, "could not serve org.icedtea.Session; exiting");
        return ExitCode::FAILURE;
    }

    tracing::info!("watching logind sleep/lock signals");
    // The signal loop supervises itself and exits the process when it can no
    // longer stay subscribed, so `join` only returns if that thread panicked.
    // Either way the daemon must not keep running with a dead logind loop (the
    // lock funnel would never fire); a non-zero exit hands recovery to systemd
    // `Restart=always`.
    match signal.join() {
        Ok(()) => {
            tracing::error!("logind signal loop ended; exiting so the service manager restarts it");
            ExitCode::FAILURE
        }
        Err(_) => {
            tracing::error!(
                "logind signal thread panicked; exiting so the service manager restarts it"
            );
            ExitCode::FAILURE
        }
    }
}

/// How long to ask again who has the bus name if the bus does not say in time. Then it is
/// worse not to lock than to do so along with another daemon.
const CLAIM_BUDGET: Duration = Duration::from_secs(20);

/// `claim` until there is an answer, or none for so long.
fn ask_for_name(
    mut claim: impl FnMut() -> zbus::Result<Claim>,
    budget: Duration,
) -> zbus::Result<Claim> {
    let started = Instant::now();
    loop {
        match claim() {
            Err(err) if bus::is_timeout(&err) && started.elapsed() < budget => {
                tracing::warn!(%err, "the bus does not say who has org.icedtea.Session; asking again");
            }
            // Whoever had it is gone by now, or soon is (see `service::claim`).
            Err(zbus::Error::NameTaken) if started.elapsed() < budget => {
                std::thread::sleep(Duration::from_millis(100));
            }
            claimed => return claimed,
        }
    }
}

/// How long the policy may stay unread before the user is told.
const POLICY_BUDGET: Duration = Duration::from_secs(10);

/// Go by the policy that is set, and by each that is set later.
fn follow_policy(flow: Arc<LockFlow>, idle: idle::IdleLock) -> std::io::Result<()> {
    let set_timeout = move |timeout_ms| idle.set_timeout(timeout_ms);
    if let Err(err) = flow.watch_locker() {
        tracing::error!(%err, "nobody checks whether the lock screen works");
    }
    let connect = icedtea_registry_schema::connect_in_time;
    power::follow(None, connect, go_by(flow, set_timeout, Instant::now()))?;
    Ok(())
}

/// What does so with what was read of it, since `started`.
fn go_by(
    flow: Arc<LockFlow>,
    set_timeout: impl Fn(Option<u64>),
    started: Instant,
) -> impl FnMut(Result<Policy, RegistryError>) {
    let mut is_known = false;
    move |policy| match policy {
        Ok(policy) => {
            is_known = true;
            let locker = policy.power.locker_command.as_deref().unwrap_or("(none)");
            tracing::info!(locker, "read the power policy");
            if !policy.damaged.is_empty() {
                tracing::error!(damaged = ?policy.damaged, "damaged lock settings; locking all the same");
            }
            set_timeout(policy.power.lock_idle_timeout_ms);
            flow.follow(policy);
            flow.check_locker();
        }
        // There may be a locker, so it does not count as there being none. Trying again
        // does not help, so the user hears of it at once.
        Err(err) if power::is_damage(&err) => {
            tracing::error!(%err, "the locker_command is damaged; trying again");
            is_known = true;
            flow.forget_policy(Trouble::LockerDamaged);
        }
        // What was known before still holds.
        Err(err) => {
            tracing::error!(%err, is_known, "cannot read the power policy; trying again");
            if !is_known && started.elapsed() >= POLICY_BUDGET {
                flow.cannot_lock(false);
            }
        }
    }
}

/// Another daemon is there and locks. The service manager starts this one again from
/// time to time, so that it takes over when that one ends.
fn leave() -> ExitCode {
    tracing::info!("another icedtea-session is running; leaving it to that");
    ExitCode::SUCCESS
}

/// Serve `org.icedtea.Session` with what was made of it so far, or as soon as nobody
/// else has the name. Another program that does must not end the locking with it, but
/// the user is told.
fn serve(mut claim: zbus::Result<Claim>, flow: Arc<LockFlow>, wm: SharedWm) -> std::io::Result<()> {
    const RETRY: Duration = Duration::from_secs(5);
    std::thread::Builder::new()
        .name("icedtea-session-service".to_string())
        .spawn(move || {
            let service = loop {
                match claim {
                    Ok(Claim::Ours(conn)) => break conn,
                    Ok(Claim::OtherDaemon) => {
                        let _ = leave();
                        std::process::exit(0);
                    }
                    Ok(Claim::Taken(by)) => {
                        if flow.name_is_taken(true) {
                            tracing::error!(%by, "another program has org.icedtea.Session; locking without it");
                        }
                    }
                    Err(err) => tracing::error!(
                        %err,
                        "could not register org.icedtea.Session; trying again"
                    ),
                }
                std::thread::sleep(RETRY);
                claim = service::claim(flow.logind(), Arc::clone(&wm));
            };
            tracing::info!("org.icedtea.Session registered");
            flow.name_is_taken(false);
            end_with(&service, &flow, "the session bus");
        })?;
    Ok(())
}

/// End once this connection is gone: what goes over it would fail from then on, and nobody
/// would know. The service manager starts the daemon again, which finds the session as it is.
/// A lock that is on its way would end with us, and is waited for.
fn end_with(conn: &icedtea_bus::Connection, flow: &LockFlow, to: &str) -> ! {
    conn.closed();
    tracing::error!("lost the connection to {to}; exiting so the service manager restarts it");
    let lost = Instant::now();
    while flow.is_about_to_lock() && lost.elapsed() < LOCKING {
        std::thread::sleep(Duration::from_millis(50));
    }
    std::process::exit(1);
}

#[cfg(test)]
mod tests {

    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use icedtea_registry::{RegistryError, Tag};
    use icedtea_registry_schema::power::{self, Policy, Power};
    use icedtea_session::flow::LockFlow;
    use icedtea_session::logind::RecordingLogind;
    use icedtea_session::notice::Trouble;
    use icedtea_session::wm_client::RecordingWm;

    use super::{POLICY_BUDGET, ask_for_name, go_by, parse_subcommand};

    /// Nothing locks along with another daemon only because the bus is slow, but a bus that
    /// never says does not keep everything from locking.
    // Mutation check: take the first answer, or ask for ever.
    #[test]
    fn who_has_the_name_is_asked_until_the_bus_says_or_the_time_is_over() {
        use icedtea_session::service::Claim;
        use std::time::Duration;
        let late = || {
            Err(zbus::Error::from(std::io::Error::from(
                std::io::ErrorKind::TimedOut,
            )))
        };
        let long = Duration::from_secs(60);
        let ours = || Err(zbus::Error::NameTaken);
        let mut answers = vec![Ok(Claim::OtherDaemon), ours(), late(), ours(), late()];
        let claimed = ask_for_name(|| answers.pop().expect("an answer"), long);
        assert!(matches!(claimed, Ok(Claim::OtherDaemon)));

        let mut asked = 0;
        let claimed = ask_for_name(
            || {
                asked += 1;
                Err(zbus::Error::InvalidReply)
            },
            long,
        );
        assert!(claimed.is_err() && asked == 1, "{asked}");

        let slow = || {
            std::thread::sleep(Duration::from_millis(20));
            late()
        };
        let started = Instant::now();
        assert!(ask_for_name(slow, Duration::from_millis(100)).is_err());
        assert!(started.elapsed() >= Duration::from_millis(100));
        assert!(ask_for_name(ours, Duration::from_millis(150)).is_err());
    }

    /// The user hears of each trouble that is new, whatever they were told before, and
    /// not again of one that is still there.
    // Mutation check: tell only the first, or do not forget the one that is gone.
    #[test]
    fn each_trouble_with_the_policy_is_told_once_until_it_is_gone() {
        use Trouble::{LockerDamaged, LockerRemembered, NoLocker, NoPolicy, PolicyDamaged};
        let logind = Arc::new(RecordingLogind::new("/session"));
        let wm = Arc::new(RecordingWm::new(false));
        let flow = Arc::new(LockFlow::without_policy(logind, wm));
        let told = Arc::<Mutex<Vec<Option<Trouble>>>>::default();
        let sink = Arc::clone(&told);
        flow.tell_user_with(Box::new(move |told| {
            sink.lock().unwrap().push(told.map(|told| told.trouble));
        }));
        let started = Instant::now() - POLICY_BUDGET;
        let mut hear = go_by(flow, |_| {}, started);
        let policy = |locker: Option<&str>, idle, damaged: &[&'static str]| {
            Ok(Policy {
                power: Power {
                    locker_command: locker.map(str::to_string),
                    lock_idle_timeout_ms: idle,
                    lock_before_sleep: true,
                },
                damaged: damaged.to_vec(),
            })
        };
        let mine = Some("mine");
        let away = || Err(RegistryError::Unavailable("away".to_string()));
        let damaged = || {
            Err(RegistryError::TypeMismatch {
                path: power::LOCKER_COMMAND.to_string(),
                expected: Tag::Str,
                got: Tag::Bool,
            })
        };
        let idle = power::LOCK_IDLE_TIMEOUT_MS;
        // `Some(None)` is that there is none any more.
        for (heard, news) in [
            (away(), Some(Some(NoPolicy))),
            (away(), None),
            (damaged(), Some(Some(LockerDamaged))),
            (damaged(), None),
            (away(), None),
            (damaged(), None),
            (policy(mine, None, &[]), Some(None)),
            (damaged(), Some(Some(LockerDamaged))),
            (policy(mine, None, &[idle]), Some(Some(PolicyDamaged))),
            // It locks when idle by now, and the text says when it does.
            (policy(mine, Some(1), &[idle]), Some(Some(PolicyDamaged))),
            (policy(mine, Some(2), &[idle]), None),
            (
                policy(mine, None, &[power::LOCKER_COMMAND, idle]),
                Some(Some(LockerRemembered)),
            ),
            (away(), None),
            (policy(None, Some(1), &[]), Some(Some(NoLocker))),
            (policy(None, Some(2), &[]), None),
            (policy(None, None, &[]), Some(None)),
            (policy(None, Some(2), &[]), Some(Some(NoLocker))),
            (policy(mine, Some(2), &[]), Some(None)),
            (damaged(), Some(Some(LockerDamaged))),
            (policy(None, None, &[]), Some(None)),
        ] {
            let what = format!("{heard:?}");
            hear(heard);
            let new = std::mem::take(&mut *told.lock().unwrap());
            assert_eq!(new, Vec::from_iter(news), "{what}");
        }
    }

    #[test]
    fn subcommands_map_to_their_session_wire_members() {
        assert_eq!(parse_subcommand("lock"), Some("Lock"));
        assert_eq!(parse_subcommand("suspend"), Some("Suspend"));
        assert_eq!(parse_subcommand("hibernate"), Some("Hibernate"));
        assert_eq!(parse_subcommand("poweroff"), Some("PowerOff"));
        assert_eq!(parse_subcommand("reboot"), Some("Reboot"));
        assert_eq!(parse_subcommand("logout"), Some("Quit"));
    }

    #[test]
    fn an_unknown_subcommand_has_no_wire_member() {
        assert_eq!(parse_subcommand("frobnicate"), None);
        assert_eq!(parse_subcommand(""), None);
    }
}
