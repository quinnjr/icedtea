//! The reload worker: one OS thread owning the blocking `ReloadClient` for
//! outbound `ReloadConfig` calls.
//!
//! `update` never blocks and never calls D-Bus (spec D8), so every save+reload
//! arrives here as a [`ReloadRequest`] and every answer leaves as a
//! `Msg::Applied` on the inbox.

use std::collections::VecDeque;
use std::sync::Arc;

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

/// Start the worker. It returns at a `Shutdown`, or when the request channel closes: what
/// was queued before the window was closed is still to be saved.
///
/// Unlike shell's worker it does **not** `process::exit` on a D-Bus failure:
/// settings is a foreground app with no unit that would restart it, and a dead
/// reload worker must leave the window usable.
pub fn spawn(
    rx: crossbeam_channel::Receiver<ReloadRequest>,
) -> Option<std::thread::JoinHandle<()>> {
    spawn_worker_on_bus(rx, None)
}

/// [`spawn`], against one named bus address — `portal::spawn_on_bus`'s
/// shape, for the same reason.
///
/// The worker's `ReloadClient` connected to `$DBUS_SESSION_BUS_ADDRESS` and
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
