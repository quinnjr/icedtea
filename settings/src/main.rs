//! `icedtea-settings` — a config editor for icedtea, built on `icedtea-ui`.
//!
//! One `App<SettingsModel, Msg>` on one `Role::Toplevel` window. Two external
//! event sources reach the loop through the toolkit's ingress: the reload
//! worker posts on the inbox, and the Displays page's second Wayland
//! connection is registered with `Window::watch_fd` and mapped to messages by
//! `App::on_fd`.

use icedtea_registry_schema::loading::{in_background, until_it_works};
use icedtea_settings::app::{MIN_SIZE, Msg, SettingsModel, WIDE_PX, update, view};
use icedtea_settings::ipc;
use icedtea_settings::model::load;
use icedtea_settings::outputs::pump::OutputsPump;
use icedtea_settings::pages::{PageId, page_from_env};
use icedtea_settings::single::{self, Start, page_from_args};
use icedtea_settings::style;
use icedtea_ui::css::cascade::CompiledSheet;
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::{App, Inbox};
use icedtea_ui::window::{Role, SurfaceSpec, Window};

const APP_ID: &str = icedtea_contract::SETTINGS_APP_ID;
const TITLE: &str = "icedtea Settings";
/// Where there is less room, the compositor gives it what there is.
const SIZE: (u32, u32) = (960, 700);
/// How long the window has nothing in it for the settings to come.
const WINDOW_WAITS: std::time::Duration = std::time::Duration::from_secs(3);

fn main() {
    icedtea_ui::icons::helper::enter();
    // The wallpapers are decoded for their small pictures.
    let gives_back = icedtea_ui::icons::heap::give_large_back();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    if !gives_back {
        tracing::warn!("the C library keeps the large pieces of memory that are freed");
    }

    let (inbox, tx) = match Inbox::new() {
        Ok(pair) => pair,
        Err(err) => {
            tracing::error!(%err, "cannot create the inbox");
            std::process::exit(1);
        }
    };
    let page = page_from_args(std::env::args()).or_else(page_from_env);
    // Before there is anything to see.
    let found_by = match single::start(None, page, tx.clone()) {
        Start::Window(found_by) => found_by,
        Start::HandedOver => return,
    };

    let spec = SurfaceSpec {
        role: Role::Toplevel,
        size: SIZE,
        title: TITLE.to_string(),
        app_id: APP_ID.to_string(),
    };
    // Nothing is drawn before there is a model, which brings the sheet.
    let unstyled = CompiledSheet::compile("");
    let mut window = match Window::open(spec, unstyled, FontDatabase::new()) {
        Ok(window) => window,
        Err(err) => {
            tracing::error!(?err, "cannot open the settings window");
            std::process::exit(1);
        }
    };

    window.set_min_size(MIN_SIZE);

    let seed_tx = tx.clone();
    let seen_tx = tx.clone();
    let workers = ipc::spawn(tx);

    // A missing output-management global is not fatal: the Displays page
    // shows its unavailable state and everything else works.
    let pump = OutputsPump::attach(&mut window).unwrap_or_else(|err| {
        tracing::warn!(%err, "no outputs pump");
        None
    });
    let watch = pump.as_ref().map(OutputsPump::watch);

    // `OutputsConnection::from_connection` roundtrips twice inside `attach`,
    // so the initial enumeration — a `HeadsChanged`, or `ManagerUnavailable` —
    // is already queued before the loop exists. `App::on_fd` only ever fires on
    // an `InputEvent::FdReady`, and after those roundtrips the socket is quiet,
    // so nothing would wake it: seed the inbox with that first drain instead of
    // stranding it. The inbox is an fd of its own, so the messages are folded
    // on the loop's first pass.
    if let Some(pump) = pump.as_ref() {
        for msg in pump.drain() {
            if seed_tx.send(msg).is_err() {
                tracing::warn!("the inbox is gone; the initial outputs enumeration was dropped");
                break;
            }
        }
    }

    // It is the bus that this needs, and not the daemon.
    let registry = icedtea_registry_schema::connect().unwrap_or_else(|err| {
        tracing::error!(%err, "cannot reach the registry");
        std::process::exit(1);
    });
    // Without the daemon the window opens on the defaults, says so, and has the settings
    // when they come, or Revert reads them.
    ipc::watch_registry(registry.clone(), seed_tx.clone());
    let from = registry.clone();
    let loading = in_background(move || until_it_works(|| load(&from)));
    let loaded = loading.recv_timeout(WINDOW_WAITS).ok();
    if loaded.is_none() {
        tracing::warn!("the saved settings have yet to be read");
        std::thread::spawn(move || {
            if let Ok(loaded) = loading.recv() {
                let result = Ok(loaded);
                let _ = seed_tx.send(Msg::ConfigLoaded { number: 0, result });
            }
        });
    }

    let mut model = SettingsModel::with_loaded(registry, loaded, workers.handles())
        .with_wallpapers(icedtea_settings::wallpaper::installed())
        .with_outputs(pump.clone());
    model.page = page.unwrap_or(PageId::Appearance);
    icedtea_ui::icons::choose_theme(model.model.saved.themes.icons.as_deref());
    let mut is_narrow = model.is_narrow;
    let mut app = App::new(model, update, view)
        .with_inbox(inbox)
        .on_frame(move |window| {
            let is_now = window.size().0 < WIDE_PX;
            if is_now != is_narrow && seen_tx.send(Msg::Narrowed(is_now)).is_ok() {
                is_narrow = is_now;
            }
        })
        .with_sheet_from(style::following())
        // A shortcut that is being set is not to be carried out.
        .with_shortcuts_while(|m| m.capturing.is_some())
        .on_active(Msg::Activated)
        .with_close(icedtea_settings::app::instead_of_closing);
    if let (Some(id), Some(pump)) = (watch, pump) {
        app = app.on_fd(id, move || pump.drain());
    }
    let outcome = app.run(window);
    // One that is started from now on has a window of its own.
    drop(found_by);
    // Apply is asynchronous: closing the window immediately after clicking it
    // used to exit while the reload worker was still inside its `redb` write,
    // and the edit was lost with no message at all. This waits, bounded, for
    // whatever is in flight.
    workers.shutdown();
    if let Err(err) = outcome {
        tracing::error!(?err, "the settings loop stopped");
        std::process::exit(1);
    }
}
