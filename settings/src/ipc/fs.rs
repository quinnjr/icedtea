//! The filesystem worker: `stat(2)` and `redb` reads, off the loop thread.
//!
//! `update` never blocks (spec D8), and two of its arms did: `Msg::
//! WallpaperEdited` ran `std::fs::metadata` on *every keystroke* — a
//! network mount or a spun-down disk stalls the whole window inside the
//! fold — and `Msg::Revert` read the registry from inside `update`
//! itself. Both now leave through `Cmd::Task` and come back as a `Msg` on
//! the inbox, the same shape the reload and portal workers already have.
//!
//! The registry may hang, and has no limit. So each read of it has a thread of its own,
//! which holds up neither the checks of a path nor the end of the program.

use icedtea_registry::Registry;
use icedtea_ui::view::InboxSender;

use crate::app::Msg;

/// What the loop asks the filesystem worker for.
pub enum FsRequest {
    /// Does this typed-or-portal-supplied path name an image this app can
    /// use? Answered with [`Msg::WallpaperValidated`].
    ValidateWallpaper { text: String },
    /// Read the registry back, for Revert. Answered with [`Msg::ConfigLoaded`], which has
    /// the same number.
    LoadConfig { registry: Registry, number: u64 },
    /// Stop once everything already queued is served.
    Shutdown,
}

/// One worker thread serving `rx` until every sender is dropped.
///
/// Degrades rather than panics under thread exhaustion, exactly as the reload
/// and portal workers do (P2-D20): with no worker the window still runs, and
/// [`crate::ipc::WorkerHandles::fs_available`] is what the model shows the
/// user instead of a control that silently does nothing.
pub fn spawn(
    rx: crossbeam_channel::Receiver<FsRequest>,
    tx: InboxSender<Msg>,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("settings-fs".to_string())
        .spawn(move || {
            while let Ok(request) = rx.recv() {
                let msg = match request {
                    FsRequest::Shutdown => return,
                    FsRequest::ValidateWallpaper { text } => Msg::WallpaperValidated {
                        text: text.clone(),
                        result: crate::model::validate_wallpaper(&text)
                            .map(|path| path.display().to_string()),
                    },
                    FsRequest::LoadConfig { registry, number } => {
                        load(registry, number, tx.clone());
                        continue;
                    }
                };
                if tx.send(msg).is_err() {
                    // Every Inbox is gone: the app exited.
                    return;
                }
            }
        })
        .map_err(|err| tracing::warn!(%err, "no settings filesystem worker thread"))
        .ok()
}

fn load(registry: Registry, number: u64, tx: InboxSender<Msg>) {
    let failed = tx.clone();
    let work = move || {
        let result = crate::model::load(&registry);
        let _ = tx.send(Msg::ConfigLoaded { number, result });
    };
    let thread = std::thread::Builder::new().name("settings-load".to_string());
    if let Err(err) = thread.spawn(work) {
        let result = Err(err.to_string());
        let _ = failed.send(Msg::ConfigLoaded { number, result });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::{Duration, Instant};

    use icedtea_ui::view::Inbox;

    use super::*;

    /// A registry that hangs does not keep the path that is typed meanwhile from being
    /// checked, nor the program from ending. What it says at last is told.
    // Mutation check: load in the worker's own loop.
    #[test]
    fn a_registry_that_hangs_holds_up_nothing_else() {
        let schema = icedtea_registry_schema::schema();
        let store = icedtea_registry::Store::in_memory(schema).expect("a store");
        let (go_on, may_go_on) = mpsc::channel::<()>();
        let may_go_on = Mutex::new(may_go_on);
        let registry = Registry::direct_failing(Arc::new(Mutex::new(store)), move |_, _| {
            // Until the sender is gone.
            let _ = may_go_on.lock().unwrap().recv();
            false
        });
        let (inbox, tx) = Inbox::new().expect("an inbox");
        let next = || {
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(20) {
                if let Some(msg) = inbox.try_recv() {
                    return msg;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("nothing came");
        };
        let (requests, asked) = crossbeam_channel::unbounded();
        let worker = spawn(asked, tx).expect("a worker");
        for request in [
            FsRequest::LoadConfig {
                registry,
                number: 7,
            },
            FsRequest::ValidateWallpaper {
                text: "/nonexistent".to_string(),
            },
            FsRequest::Shutdown,
        ] {
            requests.send(request).expect("the worker is there");
        }
        assert!(matches!(next(), Msg::WallpaperValidated { .. }));
        worker.join().expect("it ended");
        drop(go_on);
        let loaded = next();
        assert!(
            matches!(
                loaded,
                Msg::ConfigLoaded {
                    number: 7,
                    result: Ok(_)
                }
            ),
            "{loaded:?}"
        );
    }
}
