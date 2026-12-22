//! `icedtea-shell` — a layer-shell panel: a window/workspace taskbar driven by
//! `org.icedtea.Compositor`, and a clipboard popover driven by
//! `org.icedtea.Clipboard`. One `App` on one surface, one loop thread; D-Bus
//! runs on its own workers and reaches the loop through the inbox.

use std::rc::Rc;
use std::sync::Arc;

use icedtea_shell::app_icon::{BarIcons, IconWorker};
use icedtea_shell::bus_link::Bus;
use icedtea_shell::clip_client::{self, ClipCommands, ClipProxy};
use icedtea_shell::clipboard::ClipUpdate;
use icedtea_shell::compositor_client::{self, CompositorCommands, CompositorProxy};
use icedtea_shell::launcher_view;
use icedtea_shell::notif_client::{NotifUpdate, NotifierProxy};
use icedtea_shell::notif_icons;
use icedtea_shell::notif_view;
use icedtea_shell::panel::{self, Msg, Offline, PanelModel};
use icedtea_shell::style;
use icedtea_shell::taskbar::CompositorUpdate;
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::app::AppError;
use icedtea_ui::view::{App, Inbox, InboxSender, PopupEvent};
use icedtea_ui::window::{SurfaceError, Window};

fn main() {
    // Before anything else: this process may be a helper, for one icon.
    icedtea_ui::icons::helper::enter_with(notif_icons::draw);
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    if let Err(err) = run() {
        if is_disconnect(err.as_ref()) {
            tracing::info!(%err, "the compositor is gone; icedtea-shell ends");
            std::process::exit(COMPOSITOR_GONE);
        }
        tracing::error!(%err, "icedtea-shell exited");
        std::process::exit(1);
    }
}

/// The exit status if the compositor is gone, as it is after a logout. The unit takes it
/// for no failure, but starts the shell again: after a crash there is another one.
const COMPOSITOR_GONE: i32 = 75;

fn is_disconnect(err: &(dyn std::error::Error + 'static)) -> bool {
    let surface = match err.downcast_ref::<AppError>() {
        Some(AppError::Surface(err)) => Some(err),
        _ => err.downcast_ref::<SurfaceError>(),
    };
    surface.is_some_and(SurfaceError::is_disconnect)
}

/// Drain `rx` on its own thread, wrapping each value into a `Msg` for the
/// app's inbox.
///
/// The replacement for the GLib `spawn_future_local` future `bridge.rs` used:
/// there is no GLib main loop to post onto, and the `App`'s loop is a hand-rolled poll
/// over the Wayland fd plus whatever `Window::watch_fd` was given. The inbox
/// *is* that hook — `send` queues the message and writes one byte to the pipe
/// the loop already polls.
///
/// `recv_blocking` rather than an async runtime: this thread has exactly one
/// job, the D-Bus client already owns its own executor, and a blocking receive
/// costs nothing while idle. A failed send means the app dropped its `Inbox`,
/// which is how the thread learns to end.
fn forward<T: Send + 'static>(
    rx: async_channel::Receiver<T>,
    tx: InboxSender<Msg>,
    wrap: impl Fn(T) -> Msg + Send + 'static,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        loop {
            match rx.recv_blocking() {
                Ok(value) => {
                    if tx.send(wrap(value)).is_err() {
                        // The app dropped its `Inbox`: the expected shutdown
                        // path, so this stays quiet.
                        break;
                    }
                }
                Err(_) => {
                    // The D-Bus worker's sender dropped — the worker thread
                    // died. For `clip_client` this is non-fatal, so the panel
                    // is otherwise left with a permanently stale pipeline and
                    // no trace; log it so a dead worker is visible.
                    tracing::warn!(
                        "a D-Bus worker's channel closed; its updates have stopped reaching the panel"
                    );
                    break;
                }
            }
        }
    })
}

/// Wake the panel on every minute boundary so the clock advances.
///
/// The toolkit deliberately does not repaint an idle surface ("the whole
/// difference between this and a busy loop"), so a clock cannot simply be
/// read during layout: something has to ask for the redraw. This mirrors
/// `forward`'s worker + inbox shape — a message into the same inbox the
/// D-Bus forwards use — rather than adding a toolkit scheduling API (spec D5).
/// A failed send means the app dropped its inbox (shutdown), so the thread
/// ends the same quiet way `forward` does.
fn clock_tick(tx: InboxSender<Msg>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        loop {
            // Sleep to the next minute boundary, then tick. The arithmetic
            // (and its zero-on-the-boundary clamp) lives in
            // `panel::next_minute_wait`, which is unit-tested.
            let wait = panel::next_minute_wait(jiff::Zoned::now().second().unsigned_abs());
            std::thread::sleep(std::time::Duration::from_secs(wait));
            if tx.send(Msg::Tick).is_err() {
                break;
            }
        }
    })
}

/// The settings, which are read once for the whole session. So a daemon that does not
/// answer yet gets a little time.
fn load_config(registry: &icedtea_registry::Registry) -> icedtea_registry_schema::Config {
    let deadline = std::time::Instant::now() + CONFIG_BUDGET;
    loop {
        match icedtea_registry_schema::Config::load(registry) {
            Ok(config) => return config,
            Err(err) => tracing::warn!(%err, "cannot read the settings"),
        }
        if std::time::Instant::now() >= deadline {
            tracing::error!("using the default configuration");
            return icedtea_registry_schema::default_config();
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
}

/// How long [`load_config`] tries. There is no bar until then.
const CONFIG_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

fn run() -> Result<(), Box<dyn std::error::Error>> {
    // B1 Task 3: the anchored edge follows `Appearance.bar_position`.
    // An unreachable registry or a missing value reads as the default, so the
    // bar always opens.
    let config = match icedtea_registry_schema::connect() {
        Ok(registry) => load_config(&registry),
        Err(err) => {
            tracing::warn!(%err, "registry unavailable; using the default configuration");
            icedtea_registry_schema::default_config()
        }
    };
    let bar_position = config.appearance.bar_position.clone();
    // Parse once at the config boundary: warn here on unrecognized values
    // (panel::spec would warn again on its own &str path, which is why the
    // binary calls spec_for with the already-parsed position instead).
    if bar_position != "top" && bar_position != "bottom" {
        tracing::warn!(
            value = %bar_position,
            "unrecognized Appearance.bar_position, falling back to bottom"
        );
    }
    let position = panel::BarPosition::from(bar_position.as_str());
    let window = Window::open(
        panel::spec_for(position),
        style::sheet(),
        FontDatabase::new(),
    )?;
    let (inbox, tx) = Inbox::<Msg>::new()?;
    let width_tx = tx.clone();

    // B1 Task 5: the launcher's second surface lives on its own thread
    // under `launcher_view::supervise`. The panel's Start toggle reports
    // down `launcher_tx`; the supervisor reports self-closes back through
    // the panel inbox as `Msg::LauncherClosed`.
    let (launcher_tx, launcher_rx) = std::sync::mpsc::channel();
    let launcher_panel_tx = tx.clone();
    let launcher_bar = bar_position.clone();
    let icons = IconWorker::new(icedtea_ui::icons::desktop::AppIcons::from_env);
    let launcher_icons = icons.clone();
    std::thread::spawn(move || {
        launcher_view::supervise(launcher_rx, launcher_panel_tx, launcher_bar, launcher_icons);
    });

    // Each client's proxy, forward thread and worker are created together: when
    // `*Proxy::new()` fails (no session bus) the arm installs `Offline` and
    // starts no worker at all. Spawning a worker anyway would run a
    // `Connection::session()` that fails the very same way — and the compositor
    // worker's `process::exit(1)` (finding F7) would then crash-loop the whole
    // panel under systemd `Restart=on-failure`, taking the working clipboard half
    // down with it, instead of degrading gracefully behind `Offline`.
    let wm: Rc<dyn CompositorCommands> = match CompositorProxy::new() {
        Ok(proxy) => {
            let (comp_tx, comp_rx) = async_channel::unbounded::<CompositorUpdate>();
            let _comp_forward = forward(comp_rx, tx.clone(), |u| Msg::Compositor(Arc::new(u)));
            compositor_client::spawn(comp_tx);
            Rc::new(proxy)
        }
        Err(err) => {
            tracing::error!(%err, "no session bus; window commands disabled");
            Rc::new(Offline)
        }
    };
    let clip: Rc<dyn ClipCommands> = match ClipProxy::new() {
        Ok(proxy) => {
            let (clip_tx, clip_rx) = async_channel::unbounded::<ClipUpdate>();
            let _clip_forward = forward(clip_rx, tx.clone(), |u| Msg::Clip(Arc::new(u)));
            clip_client::spawn(clip_tx);
            Rc::new(proxy)
        }
        Err(err) => {
            tracing::error!(%err, "no session bus; clipboard commands disabled");
            Rc::new(Offline)
        }
    };

    // B3: the notification stack is a third surface on its own thread under
    // `notif_view::supervise`, fed by a forwarder that does all its reading
    // (fetching cards, decoding images) on a thread of its own, never the
    // stack's. Notifications are non-critical: whatever fails here, a bus that
    // cannot be reached or a thread that cannot be started, the bar runs on.
    let (notif_tx, notif_rx) = std::sync::mpsc::channel::<NotifUpdate>();
    match NotifierProxy::new(Bus::Session, notif_tx.clone()).map(Arc::new) {
        Ok(notifier) => {
            let bridge = notif_view::Bridge::new(notifier.clone(), notif_tx);
            if notif_view::start(bridge, notif_rx, &notif_view::spawn_named)
                && let Err(err) = notifier.connect()
            {
                tracing::error!(%err, "the notification link could not start; popups disabled");
            }
        }
        Err(err) => tracing::error!(%err, "no notification link; popups disabled"),
    }

    // The clock thread wakes the panel on every minute boundary; the
    // immediate tick seeds `PanelModel.clock` so the clock appears before
    // the first minute elapses rather than up to 59 s later.
    let _clock = clock_tick(tx.clone());
    let _ = tx.send(Msg::Tick);

    // P5-D9: `update` has no `&Window`, so the `clip` button's box is published
    // once per frame into the cell the model shares with it — the popover's
    // anchor. The whole frame hook is `panel::frame_hook`, the one factory the
    // integration harness calls too (M5 finding #3), so there is a single
    // source of truth for what a frame publishes.
    let mut model = PanelModel::new(wm, clip);
    model.launcher_ctl = Some(launcher_tx);
    // Task 7: the taskbar's pinned prefix starts from the launcher's persisted
    // config; the launcher reports later pin/unpin changes as
    // `Msg::TaskbarPinsChanged`, so the bar tracks them live.
    model.taskbar_pinned = icedtea_shell::launcher::resolve_taskbar_pins(
        &config.launcher.taskbar_pinned,
        &icedtea_shell::launcher::default_dirs(),
    );
    let icons_tx = tx.clone();
    model.icons = BarIcons::new(icons.client(move |found| {
        let _ = icons_tx.send(Msg::IconsResolved(found));
    }));
    panel::sync_icons(&mut model);
    let clip_rect = model.clip_rect.clone();
    let open_popover = model.open_popover_cell.clone();
    let bar_width = model.bar_width;
    // The open popover's own probe lines, written beside `$ICEDTEA_PROBE_REPORT`
    // (App::run owns that append-only file for the window's own lines). Only a
    // harness sets the env var, so this is inert in a real session.
    let popup_report = std::env::var_os("ICEDTEA_PROBE_REPORT").map(|value| {
        let mut path = std::path::PathBuf::from(value);
        path.set_extension("popups");
        path
    });

    App::new(model, panel::update, panel::view)
        .with_inbox(inbox)
        .on_popup(|ev| match ev {
            PopupEvent::Opened(key) => Some(Msg::PopoverOpened(key)),
            PopupEvent::Dismissed(key) => Some(Msg::PopoverDismissed(key)),
            // `PopupEvent` is `#[non_exhaustive]`; a future variant this
            // shell does not yet know about is simply not turned into a
            // message.
            _ => None,
        })
        .on_frame(panel::frame_hook(
            clip_rect,
            open_popover,
            popup_report,
            width_tx,
            bar_width,
        ))
        .run(window)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use icedtea_shell::panel::Msg;
    use icedtea_ui::layout::{Allocation, Rect};
    use icedtea_ui::view::Inbox;

    fn alloc(x: f32, y: f32, w: f32, h: f32) -> Allocation {
        Allocation {
            border_box: Rect::new(x, y, w, h),
            content_box: Rect::new(x, y, w, h),
            border: [0.0; 4],
            padding: [0.0; 4],
        }
    }

    /// `frame_hook`'s clip-rect publication in isolation from `Window`: the
    /// popover's anchor is the `clip` button's border box, when the window
    /// can resolve it. (`clip_border_box` now lives in the lib alongside
    /// `frame_hook`, its sole non-test caller.)
    #[test]
    fn the_clip_box_is_published_when_the_button_resolves() {
        let got = icedtea_shell::panel::clip_border_box(|id| match id {
            "clip" => Some(alloc(700.0, 0.0, 40.0, 28.0)),
            _ => None,
        });
        assert_eq!(got, Some(Rect::new(700.0, 0.0, 40.0, 28.0)));
    }

    /// Before the first layout (or if the id ever goes missing), the anchor
    /// is `None` rather than a stale box: `update` falls back to a sane
    /// default when it is.
    #[test]
    fn the_clip_box_is_none_when_the_button_has_not_resolved() {
        let got = icedtea_shell::panel::clip_border_box(|_| None);
        assert_eq!(got, None);
    }

    /// Finding F7 is an architectural invariant, not a style preference: the
    /// shell and compositor marshal the contract types independently, so a
    /// `SignatureMismatch` on `GetState` must take the process down —
    /// `Restart=on-failure` in `session/launch/units/icedtea-shell.service` then
    /// replaces the stale binary with a matching build. Logging and continuing
    /// would leave a permanently stale taskbar that systemd never restarts.
    /// A source-level assertion because the call path needs a live session bus
    /// and a running compositor.
    #[test]
    fn the_fatal_worker_path_still_exits() {
        let source = include_str!("compositor_client.rs");
        assert!(
            source.contains("std::process::exit(1)"),
            "compositor_client::spawn must still kill the process on a fatal \
             worker error (finding F7); no part may soften this into a log"
        );
    }

    /// A forward thread must not outlive the app: once the `Inbox` is dropped
    /// every `send` fails, and the thread's job is to notice and end. A leaked
    /// thread per client would keep a D-Bus connection alive after the panel
    /// closed.
    #[test]
    fn a_forward_thread_ends_when_the_app_drops_its_inbox() {
        let (inbox, tx) = Inbox::<Msg>::new().expect("inbox");
        let (value_tx, value_rx) = async_channel::unbounded::<u32>();
        let handle = super::forward(value_rx, tx, Msg::WorkspaceClicked);
        drop(inbox);
        // Enough traffic that the thread must attempt at least one send.
        for i in 0..4 {
            value_tx.send_blocking(i).expect("queue");
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !handle.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            handle.is_finished(),
            "the forward thread must end once the inbox is gone"
        );
        handle.join().expect("forward thread");
    }
}

#[cfg(test)]
mod config_tests {
    use icedtea_registry::{Registry, Store};

    #[test]
    fn settings_that_cannot_be_read_are_tried_again_for_a_while() {
        let store = Store::in_memory(icedtea_registry_schema::schema()).expect("store");
        let store = std::sync::Arc::new(std::sync::Mutex::new(store));
        let start = std::time::Instant::now();
        super::load_config(&Registry::direct(store.clone()));
        assert!(start.elapsed() < super::CONFIG_BUDGET, "control");
        let start = std::time::Instant::now();
        let config = super::load_config(&Registry::direct_failing(store, |_, _| true));
        assert!(start.elapsed() >= super::CONFIG_BUDGET);
        assert_eq!(config, icedtea_registry_schema::default_config());
    }
}
