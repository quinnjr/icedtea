//! The reload worker: one OS thread owning the blocking `ReloadClient` for
//! outbound `ReloadConfig` calls and a second, async connection subscribed to
//! the compositor's `ConfigReloaded` signal.
//!
//! `update` never blocks and never calls D-Bus (spec D8), so every save+reload
//! arrives here as a [`ReloadRequest`] and every answer leaves as a
//! `Msg::Applied` on the inbox.

use std::collections::VecDeque;
use std::sync::Arc;

use icedtea_contract::{COMPOSITOR_BUS_NAME, COMPOSITOR_IFACE};
use icedtea_registry::bus::{BACKOFF_MAX, backoff};
use icedtea_registry::signals::Signals;
use icedtea_ui::view::InboxSender;

use crate::app::Msg;
use crate::compositor_reload::{ReloadClient, ReloadOutcome};

/// What the loop thread asks the worker for.
pub enum ReloadRequest {
    /// Write what differs in `cfg` from any of `since`, then best-effort
    /// `ReloadConfig`.
    Apply {
        cfg: Arc<icedtea_registry_schema::Config>,
        since: Vec<icedtea_registry_schema::Config>,
        registry: icedtea_registry::Registry,
        answer: Answer,
    },
    /// Stop, once everything already queued has been served. `ipc::Workers::
    /// shutdown` sends this and waits: an Apply in flight is a `redb` write
    /// the app must not exit out from under.
    Shutdown,
}

/// The one answer to an Apply. If it is dropped before it was given, as when the worker is
/// gone or dies over it, that is the answer.
pub struct Answer {
    /// `None` once it was given, and in tests that do not want one.
    to: Option<InboxSender<Msg>>,
    cfg: Arc<icedtea_registry_schema::Config>,
    /// Whether the worker has begun to write.
    may_be_stored: bool,
}

impl Answer {
    #[must_use]
    pub fn new(to: Option<InboxSender<Msg>>, cfg: Arc<icedtea_registry_schema::Config>) -> Self {
        Self {
            to,
            cfg,
            may_be_stored: false,
        }
    }

    /// To nobody, if the app is gone.
    fn give(mut self, result: Result<(ReloadOutcome, Vec<String>), String>) {
        let shipped = Arc::clone(&self.cfg);
        let answer = Msg::Applied { shipped, result };
        if let Some(to) = self.to.take() {
            let _ = to.send(answer);
        }
    }
}

impl Drop for Answer {
    fn drop(&mut self) {
        if let Some(to) = self.to.take() {
            tracing::warn!("the reload worker is gone; an Apply was dropped");
            let _ = to.send(Msg::ApplyDropped {
                cfg: Arc::clone(&self.cfg),
                may_be_stored: self.may_be_stored,
            });
        }
    }
}

/// The signal member name is **not** PascalCase — zbus exposes `#[interface]`
/// *methods* in PascalCase (`ReloadConfig`) but leaves signal names alone
/// (contract §0, and `shell/src/clip_client.rs:37,41` proves both halves).
const CONFIG_RELOADED: &str = "ConfigReloaded";

/// How long [`watch_config_reloaded`] waits for a session-bus connection
/// before giving up on the `ConfigReloaded` subscription and running without
/// it.
///
/// `zbus::Connection::session()` is async but carries no deadline of its
/// own: a bus socket that accepts and then never authenticates would park
/// this detached watcher thread forever, and the "running without it"
/// degradation log below only fires on an `Err` -- never on a hang. Mirrors
/// `ipc::portal::PORTAL_CONNECT_TIMEOUT`, sized the same way.
const WATCH_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Start the worker. It returns at a `Shutdown`, or when the request channel closes: what
/// was queued before the window was closed is still to be saved.
///
/// Unlike shell's worker it does **not** `process::exit` on a D-Bus failure:
/// settings is a foreground app with no unit that would restart it, and a dead
/// reload worker must leave the window usable.
pub fn spawn(
    rx: crossbeam_channel::Receiver<ReloadRequest>,
    tx: InboxSender<Msg>,
) -> Option<std::thread::JoinHandle<()>> {
    // The signal subscription is its own thread so a long blocking
    // `ReloadConfig` cannot delay a `ConfigReloaded` and vice versa.
    spawn_watch_on_bus(tx, None);

    spawn_worker(rx)
}

/// Spawn the `ConfigReloaded` watcher thread, against `address` when named or
/// `$DBUS_SESSION_BUS_ADDRESS` (via `connect_with_timeout`) when `None`.
///
/// The `address` seam mirrors [`spawn_worker_on_bus`] and exists for the same
/// reason: a hermetic test can point the watcher at a private bus it owns
/// (`settings/tests/reload_watch.rs`) instead of the developer's live session
/// bus. Production always passes `None`.
pub fn spawn_watch_on_bus(
    tx: InboxSender<Msg>,
    address: Option<String>,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("settings-config-reloaded".to_string())
        .spawn(move || watch_config_reloaded(&tx, address.as_deref()))
        .map_err(|err| tracing::warn!(%err, "no ConfigReloaded watcher thread"))
        .ok()
}

/// The request-serving half of [`spawn`], without the `ConfigReloaded`
/// watcher.
///
/// Split out so a unit test can exercise the real worker without opening a
/// signal subscription on the developer's live session bus (finding 15).
pub fn spawn_worker(
    rx: crossbeam_channel::Receiver<ReloadRequest>,
) -> Option<std::thread::JoinHandle<()>> {
    spawn_worker_on_bus(rx, None)
}

/// [`spawn_worker`], against one named bus address — `portal::spawn_on_bus`'s
/// shape, for the same reason.
///
/// Splitting the watcher off was not enough on its own: the worker's *own*
/// `ReloadClient` still connected to `$DBUS_SESSION_BUS_ADDRESS` and
/// blocking-called `ReloadConfig` on whatever owned `org.icedtea.Compositor`
/// there, so `cargo test -p icedtea-settings` forced the developer's running
/// compositor to reload its configuration. The address travels per client
/// instead; a unit test names one nothing is listening on, which exercises
/// the whole write path and answers `CompositorAbsent`.
pub fn spawn_worker_on_bus(
    rx: crossbeam_channel::Receiver<ReloadRequest>,
    address: Option<String>,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("settings-reload".to_string())
        .spawn(move || {
            let mut client = ReloadClient::on_bus(address.as_deref());
            let mut queue = VecDeque::new();
            while let Some(first) = queue.pop_front().or_else(|| rx.recv().ok()) {
                queue.push_front(first);
                queue.extend(rx.try_iter());
                // The app waits for us, but not for a reload after each: all is saved
                // first then.
                let is_last = |request: &ReloadRequest| matches!(request, ReloadRequest::Shutdown);
                let is_closing = queue.iter().any(is_last);
                let count = if is_closing { queue.len() } else { 1 };
                let mut written = Vec::new();
                for request in queue.drain(..count) {
                    let ReloadRequest::Apply {
                        cfg,
                        since,
                        registry,
                        mut answer,
                    } = request
                    else {
                        break;
                    };
                    let since: Vec<_> = since.iter().collect();
                    answer.may_be_stored = true;
                    written.push((answer, crate::model::apply(&cfg, &since, &registry)));
                }
                let is_any_saved = written.iter().any(|(_, result)| result.is_ok());
                let outcome = match is_any_saved {
                    true => client.reload(),
                    false => ReloadOutcome::CompositorAbsent,
                };
                // The snapshot travels back with the answer: `update`
                // re-baselines `saved` from *this* config, not from whatever
                // the working copy has become while the write was in flight.
                for (answer, result) in written {
                    answer.give(result.map(|left| (outcome, left)));
                }
                if is_closing {
                    return;
                }
            }
        })
        // Fix wave: `.expect` here panicked the whole app at boot under
        // thread exhaustion, while §2.4 asks this worker to degrade — the
        // same shape, and the same handling, as the portal worker's own
        // spawn. Without a worker each Apply is dropped, which answers it, and
        // the window stays usable.
        .map_err(|err| tracing::warn!(%err, "no settings reload worker thread"))
        .ok()
}

/// Subscribe to `org.icedtea.Compositor`'s `ConfigReloaded` and post one
/// `Msg::ConfigReloaded` per signal of the compositor. Those of anyone else do not count.
///
/// After a failure — no session bus, a connection that was lost — it tries again
/// until the app is gone, which stays usable without it. Nothing here panics on a
/// malformed signal body, because the body is never deserialised.
///
/// `address` selects the bus: `None` is the session bus (production), `Some`
/// is a named address a test owns (see [`spawn_watch_on_bus`]).
fn watch_config_reloaded(tx: &InboxSender<Msg>, address: Option<&str>) {
    let mut failures = 0;
    loop {
        let began = std::time::Instant::now();
        let Err(err) = watch_once(tx, address) else {
            return;
        };
        if began.elapsed() > BACKOFF_MAX {
            failures = 0;
        }
        let wait = backoff(failures);
        failures += 1;
        tracing::info!(%err, ?wait, "no ConfigReloaded subscription; trying again");
        std::thread::sleep(wait);
    }
}

/// One connection, until it is lost. `Ok` once the app is gone.
fn watch_once(tx: &InboxSender<Msg>, address: Option<&str>) -> zbus::Result<()> {
    zbus::block_on(async {
        let conn = match address {
            Some(addr) => zbus::connection::Builder::address(addr)?.build().await?,
            None => connect_with_timeout()?,
        };
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(COMPOSITOR_BUS_NAME)?
            .interface(COMPOSITOR_IFACE)?
            .path(icedtea_contract::COMPOSITOR_PATH)?
            .build();
        let mut signals = Signals::subscribe(conn, COMPOSITOR_BUS_NAME, rule, None).await?;
        while let Some(signal) = signals.next().await {
            let is_reloaded = signal.is_ok_and(|signal| {
                let header = signal.header();
                header
                    .member()
                    .is_some_and(|member| member.as_str() == CONFIG_RELOADED)
            });
            if is_reloaded && tx.send(Msg::ConfigReloaded).is_err() {
                return Ok(());
            }
        }
        Err(zbus::Error::Failure("the bus dropped it".to_string()))
    })
}

/// [`zbus::Connection::session`], bounded by [`WATCH_CONNECT_TIMEOUT`].
///
/// The connect runs on its own short-lived thread (via the blocking API)
/// because the async connect offers no deadline of its own; on expiry this
/// returns and the helper is abandoned to finish or fail on its own, holding
/// nothing the watcher needs. Mirrors `ipc::portal::connect` /
/// `compositor_reload::connect`.
fn connect_with_timeout() -> zbus::Result<zbus::Connection> {
    let (tx, rx) = crossbeam_channel::bounded::<zbus::Result<zbus::blocking::Connection>>(1);
    let spawned = std::thread::Builder::new()
        .name("settings-config-reloaded-connect".to_string())
        .spawn(move || {
            let _ = tx.send(zbus::blocking::Connection::session());
        });
    if let Err(err) = spawned {
        return Err(zbus::Error::Failure(format!(
            "no connect-helper thread for the ConfigReloaded watcher: {err}"
        )));
    }
    rx.recv_timeout(WATCH_CONNECT_TIMEOUT)
        .unwrap_or_else(|_| {
            Err(zbus::Error::Failure(
                "the session bus did not answer".to_string(),
            ))
        })
        .map(zbus::blocking::Connection::into_inner)
}
