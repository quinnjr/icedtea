//! Worker threads and the handles `update` reaches them through.
//!
//! Everything outbound is fire-and-forget: `update` pushes onto a channel and
//! returns, and the answer arrives as a `Msg` on the app's inbox.

pub mod fs;
pub mod portal;
pub mod reload;

/// Everything `update` needs to reach a worker. Cloneable; it lives on the
/// loop thread, so nothing here has to be `Send`.
///
/// P1 ships the reload half. Contract §2.4 also specifies
/// `portal: crossbeam_channel::Sender<PortalRequest>` and
/// `choose_wallpaper(&self, current: Option<PathBuf>)`; those land with the
/// portal worker in P2 (§2.6, and §5's table assigns "§2.6 portal worker | P2"),
/// recorded as deviation P1-D7 and completed per P2-D1.
#[derive(Clone)]
pub struct WorkerHandles {
    reload: crossbeam_channel::Sender<reload::ReloadRequest>,
    portal: crossbeam_channel::Sender<portal::PortalRequest>,
    fs: crossbeam_channel::Sender<fs::FsRequest>,
    /// Where an Apply is answered. `None` in tests.
    answers: Option<InboxSender<crate::app::Msg>>,
    /// Whether a worker thread is really behind each sender.
    ///
    /// Both spawns degrade rather than panic under thread exhaustion
    /// (P2-D20), which left Apply and Browse *silently* dead: the channel
    /// accepts the request, nothing ever answers, and the buttons stayed
    /// sensitive with an empty status line. The model reads these to say so
    /// instead.
    reload_alive: bool,
    portal_alive: bool,
    fs_alive: bool,
}

impl WorkerHandles {
    /// Whether an `Apply` will be served by anything.
    #[must_use]
    pub fn reload_available(&self) -> bool {
        self.reload_alive
    }

    /// Whether a Browse click will be served by anything.
    #[must_use]
    pub fn portal_available(&self) -> bool {
        self.portal_alive
    }

    /// Whether wallpaper validation and Revert will be served by anything.
    #[must_use]
    pub fn fs_available(&self) -> bool {
        self.fs_alive
    }

    /// Queue a wallpaper-path check. Never blocks: the answer arrives as
    /// `Msg::WallpaperValidated` on the inbox.
    pub fn validate_wallpaper(&self, text: String) {
        if self
            .fs
            .send(fs::FsRequest::ValidateWallpaper { text })
            .is_err()
        {
            tracing::warn!("the filesystem worker is gone; a wallpaper check was dropped");
        }
    }

    /// Queue the small pictures of the wallpapers at `paths`. Never blocks: the answers arrive as
    /// a `Msg::WallpaperPreviewed` each.
    pub fn preview_wallpapers(&self, paths: Vec<String>) {
        let request = fs::FsRequest::PreviewWallpapers { paths };
        if self.fs.send(request).is_err() {
            tracing::warn!("the filesystem worker is gone; there is no picture of a wallpaper");
        }
    }

    /// Have the themes looked for. Never blocks: the answer arrives as [`Msg::ThemesListed`] and
    /// then [`Msg::ThemesFound`].
    ///
    /// [`Msg::ThemesListed`]: crate::app::Msg::ThemesListed
    /// [`Msg::ThemesFound`]: crate::app::Msg::ThemesFound
    pub fn find_themes(&self, wanted: crate::themes::Wanted) {
        let request = fs::FsRequest::FindThemes { wanted };
        if self.fs.send(request).is_err() {
            tracing::warn!("the filesystem worker is gone; no themes are listed");
        }
    }

    /// Queue a re-read of the registry. Never blocks: the answer arrives
    /// as `Msg::ConfigLoaded` on the inbox, with this `number`. It fails at once if the registry
    /// does, unless it `insists`.
    pub fn load_config(&self, registry: icedtea_registry::Registry, number: u64, insists: bool) {
        if self
            .fs
            .send(fs::FsRequest::LoadConfig {
                registry,
                number,
                insists,
            })
            .is_err()
        {
            tracing::warn!("the filesystem worker is gone; Revert was dropped");
        }
    }

    /// Queue a save+reload. Never blocks: the answer arrives as
    /// `Msg::Applied` on the inbox, or as `Msg::ApplyDropped` if the worker
    /// died before or over it — the window stays usable.
    pub fn apply(
        &self,
        cfg: icedtea_registry_schema::Config,
        since: Vec<icedtea_registry_schema::Config>,
        registry: icedtea_registry::Registry,
    ) {
        let cfg = std::sync::Arc::new(cfg);
        // One that cannot be sent is dropped here, which answers it.
        let _ = self.reload.send(reload::ReloadRequest::Apply {
            answer: reload::Answer::new(self.answers.clone(), cfg.clone()),
            cfg,
            since,
            registry,
        });
    }

    /// Queue a file-portal wallpaper pick. Never blocks: the answer arrives
    /// as `Msg::WallpaperChosen` or `Msg::WallpaperPickerFailed` on the
    /// inbox. A closed channel (the worker died) is logged once and dropped.
    pub fn choose_wallpaper(&self, current: Option<std::path::PathBuf>) {
        if self
            .portal
            .send(portal::PortalRequest::OpenFile { current })
            .is_err()
        {
            tracing::warn!("the portal worker is gone; Browse was dropped");
        }
    }
}

/// Handles wired to a receiver the caller keeps, with no worker thread behind
/// them — what a `SettingsModel` unit test constructs (deviation P1-D8).
///
/// P2 extends the returned tuple with the portal receiver, in this same shape
/// (P2-D1).
#[must_use]
pub fn handles_for_test() -> (
    WorkerHandles,
    crossbeam_channel::Receiver<reload::ReloadRequest>,
    crossbeam_channel::Receiver<portal::PortalRequest>,
    crossbeam_channel::Receiver<fs::FsRequest>,
) {
    let (reload_tx, reload_rx) = crossbeam_channel::unbounded();
    let (portal_tx, portal_rx) = crossbeam_channel::unbounded();
    let (fs_tx, fs_rx) = crossbeam_channel::unbounded();
    (
        WorkerHandles {
            reload: reload_tx,
            portal: portal_tx,
            fs: fs_tx,
            answers: None,
            reload_alive: true,
            portal_alive: true,
            fs_alive: true,
        },
        reload_rx,
        portal_rx,
        fs_rx,
    )
}

/// [`handles_for_test`]'s handles, but reporting that no worker ever
/// started — what `spawn` produces under thread exhaustion.
///
/// The senders are live and their receivers dropped, exactly as they are in
/// that case: a request is accepted and nothing ever answers it.
#[must_use]
pub fn dead_handles_for_test() -> WorkerHandles {
    let (handles, reload_rx, portal_rx, fs_rx) = handles_for_test();
    drop((reload_rx, portal_rx, fs_rx));
    WorkerHandles {
        reload_alive: false,
        portal_alive: false,
        fs_alive: false,
        ..handles
    }
}

/// Send [`Msg::SettingsChanged`] whenever `registry` has other settings than before, by whomever.
pub fn watch_registry(registry: icedtea_registry::Registry, tx: InboxSender<Msg>) {
    let watch = move || {
        icedtea_registry_schema::loading::until_it_works(|| {
            let changed = tx.clone();
            registry.watch("/org/icedtea".to_string(), move |_, _| {
                let _ = changed.send(Msg::SettingsChanged);
            })
        });
        // It may have been changed between the first read and this.
        let _ = tx.send(Msg::SettingsChanged);
    };
    let thread = std::thread::Builder::new().name("settings-watch".to_string());
    if let Err(err) = thread.spawn(watch) {
        tracing::warn!(%err, "not told of settings that are changed elsewhere");
    }
}

/// The worker threads themselves, kept by `main` for the whole run.
///
/// Separate from [`WorkerHandles`] because a `JoinHandle` is not `Clone` and
/// the handles are: `update` clones a `WorkerHandles` onto every `Cmd::Task`,
/// while exactly one `Workers` exists, in `main`.
pub struct Workers {
    handles: WorkerHandles,
    reload: Option<std::thread::JoinHandle<()>>,
    portal: Option<std::thread::JoinHandle<()>>,
    fs: Option<std::thread::JoinHandle<()>>,
}

/// How long [`Workers::shutdown`] waits for a worker to finish what it is
/// doing. The long case is an Apply that waits behind a blocking `ReloadConfig`, which has
/// 20 s. The reload after those that wait may be cut short: they are saved by then.
pub const SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(25);

impl Workers {
    /// The handles the model folds `Cmd::Task`s onto.
    #[must_use]
    pub fn handles(&self) -> WorkerHandles {
        self.handles.clone()
    }

    /// Ask both workers to stop and wait, bounded, for them to.
    ///
    /// Called on the way out of `main`. Apply is asynchronous (P1's
    /// `Cmd::Task` shape), so a click immediately followed by closing the
    /// window used to exit while the reload worker was still inside its
    /// `redb` write: the edit vanished with no message and no error. The
    /// `Shutdown` request is queued *behind* whatever is already in the
    /// channel, so waiting for the worker to reach it is waiting for that
    /// write to land.
    ///
    /// The **portal** worker is told to stop but never waited for. Its
    /// blocking unit of work is a file chooser a human is looking at, bounded
    /// only by `PORTAL_TIMEOUT` (five minutes), so joining it would make
    /// quitting with a chooser open stall for the whole `SHUTDOWN_TIMEOUT`
    /// every time. It holds nothing that has to reach disk — the reason this
    /// function exists at all — and the process is exiting.
    pub fn shutdown(self) {
        let _ = self.handles.reload.send(reload::ReloadRequest::Shutdown);
        let _ = self.handles.portal.send(portal::PortalRequest::Shutdown);
        let _ = self.handles.fs.send(fs::FsRequest::Shutdown);
        drop(self.handles);
        drop(self.portal);
        let deadline = std::time::Instant::now() + SHUTDOWN_TIMEOUT;
        for worker in [self.reload, self.fs] {
            let Some(worker) = worker else { continue };
            while !worker.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            if worker.is_finished() {
                let _ = worker.join();
            } else {
                tracing::warn!("a settings worker did not stop in time; exiting without it");
            }
        }
    }
}

use icedtea_ui::view::InboxSender;

use crate::app::Msg;

/// Start every worker against `tx` and return their handles.
///
/// P1 starts the reload worker; P2 starts the portal worker here too, from
/// the same `tx` (deviation P1-D7, completed per P2-D1); this signature is
/// contract §2.4's final one and does not change when it does.
#[must_use]
pub fn spawn(tx: InboxSender<crate::app::Msg>) -> Workers {
    let (reload_tx, reload_rx) = crossbeam_channel::unbounded();
    let (portal_tx, portal_rx) = crossbeam_channel::unbounded();
    // The join handles are kept, not dropped: `Workers::shutdown` is what
    // makes an Apply survive the window closing under it.
    let (fs_tx, fs_rx) = crossbeam_channel::unbounded();
    let reload = reload::spawn(reload_rx, tx.clone());
    let portal = portal::spawn(portal_rx, tx.clone());
    let fs = fs::spawn(fs_rx, tx.clone());
    Workers {
        handles: WorkerHandles {
            reload: reload_tx,
            portal: portal_tx,
            fs: fs_tx,
            answers: Some(tx),
            reload_alive: reload.is_some(),
            portal_alive: portal.is_some(),
            fs_alive: fs.is_some(),
        },
        reload,
        portal,
        fs,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    /// The request round trip, with no D-Bus anywhere near it.
    ///
    /// This used to call the real `spawn`, which opens a session-bus watcher
    /// and blocking-calls `ReloadConfig` on whatever owns
    /// `org.icedtea.Compositor` on the developer's *live* bus — a `cargo test
    /// -p icedtea-settings` forced a real reload of the running compositor and
    /// raced its `ConfigReloaded` against this test's own `Msg::Applied`.
    /// [`super::handles_for_test`] (P1-D8) is what a unit test uses; the
    /// worker's own end-to-end proof is `tests/live_apply.rs`, which runs
    /// against a real compositor deliberately.
    ///
    /// Mutation check: drop the `cfg` from `WorkerHandles::apply`'s request
    /// and this stops compiling; send `default_config()` instead and the
    /// accent assertion fails. Restore.
    #[test]
    fn an_apply_reaches_the_worker_with_the_config_and_the_registry() {
        let (handles, reload_rx, _portal_rx, _fs_rx) = super::handles_for_test();
        let since = icedtea_registry_schema::default_config();
        let mut cfg = since.clone();
        cfg.appearance.palette.accent = "#ff00aa".to_string();
        handles.apply(cfg, vec![since], crate::app::tests::direct_registry());

        match reload_rx.recv_timeout(Duration::from_secs(1)) {
            Ok(super::reload::ReloadRequest::Apply { cfg, registry, .. }) => {
                assert_eq!(cfg.appearance.palette.accent, "#ff00aa");
                assert!(
                    registry.seq().is_ok(),
                    "the request carries a usable handle"
                );
            }
            other => panic!("expected an Apply request, got one: {}", other.is_ok()),
        }
    }

    /// The reload worker really does write the config and answer on the
    /// inbox — over its own channel, with no `ipc::spawn` (so no
    /// `ConfigReloaded` watcher) and against a bus address nothing is
    /// listening on (so no `ReloadConfig` on the developer's live bus, which
    /// would make their running compositor re-read its configuration in the
    /// middle of `cargo test`). The write path is exercised in full; the
    /// D-Bus half fails fast and is asserted as `CompositorAbsent`.
    ///
    /// Mutation check: drop the `to.send(...)` in `reload::Answer::give`; this test times out and
    /// fails. Restore.
    #[test]
    fn the_reload_worker_writes_the_config_and_answers_on_the_inbox() {
        let registry = crate::app::tests::direct_registry();
        let (inbox, tx) = icedtea_ui::view::Inbox::<crate::app::Msg>::new().expect("inbox");
        let (req_tx, req_rx) = crossbeam_channel::unbounded();
        let worker = super::reload::spawn_worker_on_bus(
            req_rx,
            Some("unix:path=/nonexistent/icedtea-no-such-bus".to_string()),
        )
        .expect("the reload worker starts");

        let mut cfg = icedtea_registry_schema::default_config();
        cfg.appearance.palette.accent = "#ff00aa".to_string();
        let cfg = std::sync::Arc::new(cfg);
        req_tx
            .send(super::reload::ReloadRequest::Apply {
                answer: super::reload::Answer::new(Some(tx), cfg.clone()),
                cfg,
                since: vec![icedtea_registry_schema::default_config()],
                registry: registry.clone(),
            })
            .expect("queue the apply");

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut applied = None;
        while std::time::Instant::now() < deadline && applied.is_none() {
            applied = inbox.try_recv();
            std::thread::sleep(Duration::from_millis(20));
        }
        match applied {
            Some(crate::app::Msg::Applied {
                result: Ok((crate::compositor_reload::ReloadOutcome::CompositorAbsent, _)),
                ..
            }) => {}
            other => panic!("expected Msg::Applied(Ok(CompositorAbsent)), got {other:?}"),
        }
        let on_disk = icedtea_registry_schema::Config::load(&registry).expect("read back");
        assert_eq!(on_disk.appearance.palette.accent, "#ff00aa");

        let _ = req_tx.send(super::reload::ReloadRequest::Shutdown);
        worker.join().expect("the worker stops when asked");
        assert!(inbox.try_recv().is_none(), "one answer");
    }

    /// The window is closed while more than one Apply waits.
    // Mutation check: stop as soon as nobody listens to the answers.
    #[test]
    fn each_apply_from_before_the_window_was_closed_is_saved() {
        let registry = crate::app::tests::direct_registry();
        let (inbox, tx) = icedtea_ui::view::Inbox::<crate::app::Msg>::new().expect("inbox");
        let (handles, reload_rx, _portal_rx, _fs_rx) = super::handles_for_test();
        let handles = super::WorkerHandles {
            answers: Some(tx),
            ..handles
        };
        let mut saved = icedtea_registry_schema::default_config();
        for accent in ["#000001", "#000002", "#000003"] {
            let since = saved.clone();
            saved.appearance.palette.accent = accent.to_string();
            handles.apply(saved.clone(), vec![since], registry.clone());
        }
        drop(inbox);
        let nowhere = Some("unix:path=/nonexistent/icedtea-no-such-bus".to_string());
        let workers = super::Workers {
            reload: super::reload::spawn_worker_on_bus(reload_rx, nowhere),
            handles,
            portal: None,
            fs: None,
        };
        workers.shutdown();
        let stored = icedtea_registry_schema::Config::load(&registry).expect("read back");
        assert_eq!(stored.appearance.palette.accent, "#000003");
    }

    /// The worker is gone, before it got a request, over it, or with it still to come: each
    /// is answered once, the user is told, and only what it had begun to write may be saved,
    /// which they are still told after the next ones.
    // Mutation check: answer for what could not be sent only, for the last one only, or
    // twice; or take any of them for one that may be saved, or none.
    #[test]
    fn an_apply_that_the_worker_is_gone_for_is_answered() {
        use crate::app::{Msg, SettingsModel, update};
        // How many wait, whether the worker dies over the first of them, and how many come
        // after that.
        for (waiting, has_begun, late) in [
            (0, false, 1),
            (0, false, 2),
            (1, false, 0),
            (3, false, 1),
            (1, true, 0),
            (1, true, 1),
            (3, true, 2),
        ] {
            let what = format!("{waiting} waiting, begun: {has_begun}, {late} late");
            let (inbox, tx) = icedtea_ui::view::Inbox::<Msg>::new().expect("inbox");
            let (handles, reload_rx, _portal_rx, _fs_rx) = super::handles_for_test();
            let handles = super::WorkerHandles {
                answers: Some(tx),
                ..handles
            };
            let mut m = SettingsModel::new(crate::app::tests::direct_registry(), handles);
            // The worker does not survive to touch it.
            let schema = icedtea_registry_schema::schema();
            let store = icedtea_registry::store::Store::in_memory(schema).expect("store");
            m.registry = icedtea_registry::Registry::direct_failing(
                std::sync::Arc::new(std::sync::Mutex::new(store)),
                |_, _| panic!("on purpose"),
            );
            let apply = |m: &mut SettingsModel, count: usize| {
                for _ in 0..count {
                    // Each is another one.
                    m.model.working.appearance.bar_height += 1;
                    match update(m, Msg::Apply) {
                        icedtea_ui::view::Cmd::Task(task) => task(),
                        other => panic!("expected a Cmd::Task, got {other:?}"),
                    }
                }
            };
            let before = m.model.working.clone();
            apply(&mut m, waiting);
            assert!(inbox.try_recv().is_none(), "{what}");
            if has_begun {
                let nowhere = Some("unix:path=/nonexistent/icedtea-no-such-bus".to_string());
                let worker = super::reload::spawn_worker_on_bus(reload_rx, nowhere);
                assert!(worker.expect("it starts").join().is_err(), "{what}");
            } else {
                drop(reload_rx);
            }
            apply(&mut m, late);
            for _ in 0..waiting + late {
                assert!(!m.applying.is_empty(), "{what}");
                update(&mut m, inbox.try_recv().expect("an answer"));
                assert!(m.said().contains("saved. Restart"), "{}", m.said());
                assert_eq!(m.said().contains("may not be"), has_begun, "{what}");
            }
            assert!(inbox.try_recv().is_none(), "{what}");
            assert!(m.applying.is_empty() && m.is_dirty(), "{what}");
            let status = m.said();
            update(&mut m, Msg::ConfigReloaded);
            assert_eq!(m.said(), status, "{what}");
            m.model.working = before;
            assert_eq!(m.is_dirty(), has_begun, "{what}");
        }
    }

    /// A worker that could not be started says so, rather than accepting
    /// requests nothing will ever answer.
    #[test]
    fn handles_report_whether_a_worker_is_behind_them() {
        let (handles, _reload_rx, _portal_rx, _fs_rx) = super::handles_for_test();
        assert!(handles.reload_available());
        assert!(handles.portal_available());
        assert!(handles.fs_available());
    }
}
