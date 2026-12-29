//! `icedtea-shell` — a layer-shell panel: a window/workspace taskbar driven by
//! `org.icedtea.Compositor`, and a clipboard popover driven by
//! `org.icedtea.Clipboard`. One `App` on one surface, one loop thread; D-Bus
//! runs on its own workers and reaches the loop through the inbox.

use std::rc::Rc;
use std::sync::Arc;

use icedtea_contract::SHELL_BUS_NAME;
use icedtea_registry_schema::Config;
use icedtea_registry_schema::loading::{in_background, until_it_works};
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
use icedtea_shell::system_client::{self, Commands};
use icedtea_shell::taskbar::CompositorUpdate;
use icedtea_shell::tray::SystemUpdate;
use icedtea_shell::tray_items;
use icedtea_shell::tray_keys;
use icedtea_shell::tray_store::TrayStore;
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::app::AppError;
use icedtea_ui::view::{App, Inbox, InboxSender};
use icedtea_ui::window::{SurfaceError, Window};

fn main() {
    // Before anything else: this process may be a helper, for one icon.
    icedtea_ui::icons::helper::enter_with(notif_icons::draw);
    let failed = icedtea_ui::icons::heap::keep_small();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    for failed in failed {
        tracing::warn!(%failed, "freed memory is kept");
    }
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
    let app = err.downcast_ref::<AppError>();
    let surface = err.downcast_ref::<SurfaceError>();
    app.is_some_and(AppError::is_disconnect) || surface.is_some_and(SurfaceError::is_disconnect)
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
                    // died, which it does only if it panics. The panel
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

/// Read the settings, which is done once for the whole session. If that takes longer than
/// `budget` it is the defaults for now, and what comes later comes from the receiver.
fn load_config(
    read: impl FnMut() -> Result<Config, String> + Send + 'static,
    budget: std::time::Duration,
) -> (Config, Option<std::sync::mpsc::Receiver<Config>>) {
    let loading = in_background(move || until_it_works(read));
    match loading.recv_timeout(budget) {
        Ok(config) => (config, None),
        Err(_) => {
            tracing::error!("the settings have yet to be read; starting with the defaults");
            (icedtea_registry_schema::default_config(), Some(loading))
        }
    }
}

/// How long there is no bar for the settings.
const CONFIG_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

/// Set for a shell that has taken the place of another, which was at the wrong edge. It never
/// does that again: a registry that is slow each time would have it do so for ever.
const REPLACES: &str = "ICEDTEA_SHELL_REPLACES";

/// Go by the settings that came late, in a bar that is at the edge `shown`. Its pins come from
/// the menu's store.
fn config_came_late(config: &Config, shown: panel::BarPosition) {
    let wanted = panel::BarPosition::from(config.appearance.bar_position.as_str());
    if wanted != shown && std::env::var_os(REPLACES).is_none() {
        // The edge is that of the surface, and of all that opens from it.
        tracing::warn!("the bar belongs at the other edge; starting again");
        use std::os::unix::process::CommandExt as _;
        if let Ok(shell) = std::env::current_exe() {
            let args = std::env::args_os().skip(1);
            let err = std::process::Command::new(shell)
                .args(args)
                .env(REPLACES, "1")
                .exec();
            tracing::error!(%err, "cannot start again; the bar stays where it is");
        }
    }
}

fn taskbar_pins(config: &Config) -> Vec<icedtea_shell::launcher::TaskbarPin> {
    icedtea_shell::launcher::resolve_taskbar_pins(
        &config.launcher.taskbar_pinned,
        &icedtea_shell::launcher::default_dirs(),
    )
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    // B1 Task 3: the anchored edge follows `Appearance.bar_position`.
    // An unreachable registry or a missing value reads as the default, so the
    // bar always opens.
    let read = || {
        let registry = icedtea_registry_schema::connect().map_err(|err| err.to_string())?;
        Config::load(&registry)
    };
    let (config, late) = load_config(read, CONFIG_BUDGET);
    style::set_look(style::Look::from(&config.appearance));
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
    let bar_height = config.appearance.bar_height;
    let window = Window::open(
        panel::spec_for(position, bar_height),
        style::sheet_in(&style::look(), style::For::Panel),
        FontDatabase::new(),
    )?;
    let (inbox, tx) = Inbox::<Msg>::new()?;
    let width_tx = tx.clone();
    let look_tx = tx.clone();
    let _listening = style::on_change(move || drop(look_tx.send(Msg::LookChanged)));
    let height_tx = tx.clone();
    let last_height = std::cell::Cell::new(bar_height);
    style::follow_settings(move |appearance| {
        if last_height.replace(appearance.bar_height) != appearance.bar_height {
            let _ = height_tx.send(Msg::BarHeightChanged(appearance.bar_height));
        }
    });
    if let Some(late) = late {
        std::thread::spawn(move || {
            if let Ok(config) = late.recv() {
                config_came_late(&config, position);
            }
        });
    }

    // B1 Task 5: the launcher's second surface lives on its own thread
    // under `launcher_view::supervise`. The panel's Start toggle reports
    // down `launcher_tx`; the supervisor reports self-closes back through
    // the panel inbox as `Msg::LauncherClosed`.
    let (launcher_tx, launcher_rx) = crossbeam_channel::unbounded();
    let launcher_panel_tx = tx.clone();
    let launcher_bar = bar_position.clone();
    let icons = IconWorker::new(icedtea_ui::icons::desktop::AppIcons::from_env);
    let launcher_icons = icons.clone();
    let stage = Arc::<panel::LauncherStage>::default();
    let launcher_stage = Arc::clone(&stage);
    std::thread::spawn(move || {
        launcher_view::supervise(
            launcher_rx,
            launcher_panel_tx,
            launcher_bar,
            launcher_icons,
            launcher_stage,
        );
    });

    // Each client's proxy, forward thread and worker are created together: when
    // `*Proxy::new()` fails (no session bus) the arm installs `Offline` and
    // starts no worker at all. Spawning a worker anyway would run a
    // `Connection::session()` that fails the very same way — and the compositor
    // worker's `process::exit(1)` (finding F7) would then crash-loop the whole
    // panel under systemd `Restart=on-failure`, taking the working clipboard half
    // down with it, instead of degrading gracefully behind `Offline`.
    let mut ask_layout: Option<Rc<dyn Fn()>> = None;
    let wm: Rc<dyn CompositorCommands> = match CompositorProxy::new() {
        Ok(proxy) => {
            let (comp_tx, comp_rx) = async_channel::unbounded::<CompositorUpdate>();
            let _comp_forward = forward(comp_rx, tx.clone(), |u| Msg::Compositor(Arc::new(u)));
            compositor_client::spawn(comp_tx);
            // It goes with the connection, and the shell with that.
            if let Err(err) = proxy.connection().request_name(SHELL_BUS_NAME) {
                tracing::warn!(%err, "the start menu will miss what is typed before it is there");
            }
            compositor_client::end_with(proxy.connection(), "the compositor");
            let (conn, layout_tx) = (proxy.connection(), tx.clone());
            ask_layout = Some(Rc::new(move || {
                let tx = layout_tx.clone();
                compositor_client::ask_layout(conn.clone(), move |layout| {
                    let _ = tx.send(Msg::ScreenLayout(layout));
                });
            }));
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
            compositor_client::end_with(proxy.connection(), "the clipboard");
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
    model.bar_height.set(bar_height);
    model.switcher.ask = ask_layout;
    model.launcher_ctl = Some(launcher_tx);
    model.launcher_stage = stage;
    // Task 7: the taskbar's pinned prefix starts from the launcher's persisted
    // config; the launcher reports later pin/unpin changes as
    // `Msg::TaskbarPinsChanged`, so the bar tracks them live.
    model.taskbar_pinned = taskbar_pins(&config);
    let icons_tx = tx.clone();
    model.icons = BarIcons::new(icons.client(move |found| {
        let _ = icons_tx.send(Msg::IconsResolved(found));
    }));
    panel::sync_icons(&mut model);
    let places_tx = tx.clone();
    let system_tx = tx.clone();
    let client = system_client::follow(Bus::Session, move |news| {
        system_tx.send(Msg::System(Arc::new(news))).is_ok()
    });
    let items_tx = tx.clone();
    let items = tray_items::follow(Bus::Session, move |news| {
        let news = Arc::new(SystemUpdate::Item(news));
        items_tx.send(Msg::System(news)).is_ok()
    });
    let items = items.inspect_err(|err| tracing::error!(%err, "no icons of other programs"));
    model.commands = Arc::new(Commands {
        devices: client,
        items: items.ok(),
    });
    model.tray_keys.start = Some(tray_keys::starter(
        tx.clone(),
        position == panel::BarPosition::Top,
        Arc::clone(&model.commands),
    ));
    model.tray_store = Some(TrayStore::new(
        icedtea_registry_schema::connect,
        move |places| places_tx.send(Msg::TrayPlaces(places)).is_ok(),
    ));
    let boxes = model.boxes();
    let open_popover = model.open_popover_cell.clone();
    let dismissed = model.dismissed_popover.clone();
    let bar_width = model.bar_width;
    let bar_height = model.bar_height.clone();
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
        .with_sheet_from(style::following(style::For::Panel))
        .on_popup(panel::popup_hook(dismissed))
        .on_frame(panel::frame_hook(
            boxes,
            open_popover,
            popup_report,
            width_tx,
            bar_width,
            bar_height,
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
    /// can resolve it. (`border_box_of` now lives in the lib alongside
    /// `frame_hook`, its sole non-test caller.)
    #[test]
    fn the_clip_box_is_published_when_the_button_resolves() {
        let got = icedtea_shell::panel::border_box_of("clip", |id| match id {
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
        let got = icedtea_shell::panel::border_box_of("clip", |_| None);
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
        // Enough traffic that the thread must attempt at least one send. It may have ended after the
        // first one already.
        for i in 0..4 {
            let _ = value_tx.send_blocking(i);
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
    use std::sync::mpsc;
    use std::time::Duration;

    use icedtea_registry_schema::{Config, default_config};

    fn stored() -> Config {
        let mut config = default_config();
        config.launcher.taskbar_pinned = vec!["stored".to_string()];
        config
    }

    /// The bar comes up on the defaults, and has the settings of a registry that was silent or
    /// being started again when they come.
    // Mutation check: do not keep the receiver; read without a limit.
    #[test]
    fn settings_that_come_late_are_gone_by_all_the_same() {
        let (at_once, none) = super::load_config(|| Ok(stored()), Duration::from_secs(20));
        assert_eq!((at_once, none.is_none()), (stored(), true));

        let (answer, registry) = mpsc::channel::<Result<Config, String>>();
        let read = move || registry.recv().expect("an answer");
        let (config, late) = super::load_config(read, Duration::from_millis(100));
        assert_eq!(config, default_config());
        answer.send(Err("it is started again".into())).unwrap();
        answer.send(Ok(stored())).unwrap();
        let late = late.expect("it is waited for");
        let config = late.recv_timeout(Duration::from_secs(20)).expect("it came");
        assert_eq!(config, stored());
    }
}
