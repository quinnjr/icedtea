//! The B1 app launcher surface (Task 5): a Win7/10-style Start menu as a
//! dedicated layer-shell surface in the shell process.
//!
//! The pure core (`launcher/`) owns the index, matcher and stores; this
//! module owns the surface: [`spec()`] (corner-anchored `Layer::Top` with
//! exclusive keyboard focus), [`LauncherModel`]/[`LauncherMsg`]/[`update`]
//! (search → filter → Enter-to-launch, arrows across panes, Escape close,
//! right-click context menus) and [`view()`] (a top strip with the search box
//! and user chip, a left icon rail with power at its bottom, then the
//! mode-dispatched content: the pinned grid + tiles, or the A–Z list).
//!
//! The power row invokes the `icedtea-session` CLI per `launcher::power_argv`;
//! every failure surfaces as `status`, never silently.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use crossbeam_channel::select;
use icedtea_ui::layout::{Align, Rect};
use icedtea_ui::view::builders::{
    BoxExt, ImageExt, LabelExt, ScrolledWindowExt, SearchEntryExt, box_, button, button_from,
    image_named, label, scrolled_window, search_entry,
};
use icedtea_ui::view::{Cmd, InboxSender, PopupEvent, View};
use icedtea_ui::widgets::{Orientation, Policy};
use icedtea_ui::window::keyboard::{KeyEvent, Mods};
use icedtea_ui::window::pointer::{BTN_LEFT, BTN_RIGHT};
use icedtea_ui::window::popup::{PopupAnchorPoint, PopupKey, Positioner};
use icedtea_ui::window::{LayerSpec, Role, SurfaceSpec, Window};
use unicode_width::UnicodeWidthChar;
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};
use xkbcommon::xkb;

use icedtea_registry::RegistryError;
use icedtea_registry_schema::LauncherConfig;
use icedtea_registry_schema::behavior::{DEFAULT_TERMINAL, terminal_argv};
use icedtea_ui::icons::entry::{self, desktop_paths, fingerprint, try_exec_resolves};

use crate::app_icon::{IconClient, IconWorker, Resolved, app_image, badge};
use crate::compositor_client::CompositorCommands;
use crate::launcher::menu_store::{Loaded, MenuStore, Saving};
use crate::launcher::opener::{Opener, Unseen};
use crate::launcher::provider::SETTINGS_PAGES;
use crate::launcher::user_dirs::{
    CLICK_ANSWER, Folder, FolderReader, FoldersProvider, Places, why_gone,
};
use crate::launcher::{
    AppsProvider, DesktopEntry, DesktopIndex, FilesProvider, Matcher, PinStore, ProviderKind,
    RecencyStore, SearchProvider, SearchResult, SettingsProvider, TileStore, default_dirs,
    power_argv, power_earlier_message, power_error_message, power_name, power_silent_message,
    power_timeout_message, power_waiting_message, rank_results,
    run_power_command as core_run_power_command,
};
use crate::panel::{LauncherCtl, LauncherStage, clamp_label};

/// The launcher panel's size: a Win10-Start-shaped menu. Fixed so the
/// layer surface never resizes under the compositor mid-session.
pub const LAUNCHER_SIZE: (u32, u32) = (640, 600);

/// The room the panel's drop shadow gets, on its right and on the side away
/// from the bar. Transparent, and outside [`input_region`].
pub const SHADOW_INSET: u32 = 24;

/// The layer surface: the panel plus its [`SHADOW_INSET`].
pub const SURFACE_SIZE: (u32, u32) = (
    LAUNCHER_SIZE.0 + SHADOW_INSET,
    LAUNCHER_SIZE.1 + SHADOW_INSET,
);

/// Where the surface takes pointer input, in surface pixels: the panel alone, so
/// a click on the shadow reaches the window beneath it. The panel hugs the bar,
/// so the inset is above it for a bottom bar and below it for a top one.
#[must_use]
pub fn input_region(bar_position: &str) -> Rect {
    let inset = if bar_position == "top" {
        0.0
    } else {
        SHADOW_INSET as f32
    };
    Rect::new(0.0, inset, LAUNCHER_SIZE.0 as f32, LAUNCHER_SIZE.1 as f32)
}

/// Where the keyboard focus lands on open: the search box, not the rail's
/// first button, though the rail comes first.
pub const AUTOFOCUS_ID: &str = "launcher_search";

/// The rail's width: one column of 48 px icon buttons.
pub const RAIL_PX: i32 = 48;

/// A rail or search glyph, in px.
const RAIL_ICON_PX: i32 = 18;

/// A tile's app icon, in px.
const TILE_ICON_PX: i32 = 32;

/// A list row's app icon, in px.
const ROW_ICON_PX: i32 = 24;

/// A tile's height, in px, border and padding included.
pub const TILE_HEIGHT_PX: i32 = 96;

/// A tile's border and padding, both sides, in px (`.launcher-tile` in
/// `style.css`). A size request floors the content box, so a tile asks for
/// its size less this.
const TILE_CHROME_PX: i32 = 26;

/// The gap between tiles, both ways, in px.
const TILE_GAP_PX: i32 = 8;

/// The context menu's surface width: a narrow column of action rows.
pub const MENU_WIDTH: u32 = 200;

/// The context menu's surface height for `rows` actions. It has to fit: a
/// click on an empty part of the popup is a click on the menu, which then
/// stays open.
fn menu_height(rows: usize) -> u32 {
    // The menu's 4px padding and 1px border, both ends, round 36px rows.
    10 + 36 * u32::try_from(rows).unwrap_or(1)
}

/// One tile grid column in px: a size-`n` tile requests `n` columns of
/// width plus the gaps between them. Four columns and three gaps (528 px)
/// fit the content column (640 - the rail - padding, with room for the
/// scrollbar).
pub const TILE_PX: i32 = 126;

/// Columns in a tile row. A tile's group `size` is its column span, so a
/// size-2 tile takes half a row (spec §4's row-major grid).
pub const TILE_COLUMNS: u32 = 4;

/// The launcher's surface: corner-anchored `Layer::Top`, keyboard-exclusive,
/// no exclusive zone.
///
/// The anchored corner follows `Appearance.bar_position` (`"bottom"`
/// default, `"top"` option — the same knob as [`crate::panel::spec`], never
/// a setting of its own): bottom anchors Left+Bottom, anything else
/// Left+Top. Unlike the bar it never spans an output edge (no Right
/// anchor). `keyboard: Exclusive` — verified against
/// `wayland-protocols-wlr`'s own `wlr-layer-shell-unstable-v1.xml`
/// (`keyboard_interactivity/exclusive`): the menu needs keyboard focus,
/// where the panel takes `None`. `exclusive_zone: 0`: the menu overlays,
/// never pushing windows around (spec §Architecture).
#[must_use]
pub fn spec(bar_position: &str) -> SurfaceSpec {
    let edge = if bar_position == "top" {
        zwlr_layer_surface_v1::Anchor::Top
    } else {
        zwlr_layer_surface_v1::Anchor::Bottom
    };
    SurfaceSpec {
        role: Role::Layer(LayerSpec {
            layer: zwlr_layer_shell_v1::Layer::Top,
            anchor: zwlr_layer_surface_v1::Anchor::Left | edge,
            margin: [0, 0, 0, 0],
            exclusive_zone: 0,
            keyboard: zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive,
        }),
        size: SURFACE_SIZE,
        // A layer surface has no `namespace` field: `title` is the namespace.
        title: icedtea_contract::LAUNCHER_NAMESPACE.to_string(),
        app_id: "org.icedtea.Launcher".to_string(),
    }
}

/// Re-exported for the power row's existing call sites: the enum itself
/// lives in the pure core (`launcher`) beside its argv contract.
pub use crate::launcher::PowerAction;

/// A place beside a tile of a group.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TilePlace {
    /// The tiles of the group that are shown.
    pub shown: Arc<[String]>,
    /// Which of them.
    pub index: usize,
    /// Whether it is after that one, or before.
    pub is_after: bool,
}

impl TilePlace {
    /// Where a tile lands that is dropped at `(x, y)` in the grid of a group whose tiles are `span`
    /// columns wide: the half of a tile that is there decides, or the nearer one from between two.
    /// The room after the last tile is the group's end.
    fn at(shown: &Arc<[String]>, span: u32, (x, y): (f64, f64)) -> Option<Self> {
        let last = shown.len().checked_sub(1)?;
        let per_row = tiles_per_row(span);
        let gap = f64::from(TILE_GAP_PX);
        let width = f64::from(tile_width(span)) + gap;
        let height = f64::from(TILE_HEIGHT_PX) + gap;
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a place in the menu, and none below nothing"
        )]
        let count = |at: f64, of: f64| ((at + gap / 2.0) / of).max(0.0) as usize;
        let row = count(y, height).min(last / per_row);
        let column = count(x, width).min(per_row - 1);
        let index = row * per_row + column;
        #[allow(clippy::cast_precision_loss, reason = "a few columns")]
        let middle = column as f64 * width + (width - gap) / 2.0;
        Some(TilePlace {
            shown: Arc::clone(shown),
            index: index.min(last),
            is_after: index > last || x >= middle,
        })
    }
}

/// A tile on its way to another place.
struct TileDrag {
    source: String,
    place: Option<TilePlace>,
}

impl TileDrag {
    /// The tile that it would land beside, and whether after that one. None where a drop would
    /// change nothing of what is shown.
    fn target(&self) -> Option<(&str, bool)> {
        let place = self.place.as_ref()?;
        let own = place.shown.iter().position(|id| *id == self.source);
        let new = place.index + usize::from(place.is_after);
        if own.is_some_and(|own| new == own || new == own + 1) {
            return None;
        }
        Some((place.shown.get(place.index)?, place.is_after))
    }
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum LauncherMsg {
    /// The mode or the accent has changed: the sheet is the news ([`crate::style`]).
    LookChanged,
    /// The search box changed (per keystroke and debounced alike).
    SearchChanged(String),
    /// Enter inside the search box.
    SearchActivated,
    /// Text typed while something other than the search box had the focus. It
    /// is a search all the same, and the box takes over from here.
    Typed(String),
    /// Arrow keys: Up/Down move within the filtered list, Left/Right jump
    /// across panes (pinned / tiles / all-apps section starts).
    MoveUp,
    MoveDown,
    MoveLeft,
    MoveRight,
    /// Enter outside the search box: launch the selection, else the top hit.
    ActivateSelected,
    /// Activate one result: an app (id), a settings page (name), or a file
    /// (absolute path). Left-click on any row folds this, and the `kind`
    /// picks the activation path ([`LauncherModel::activate`]).
    ActivateResult {
        /// Which provider the result came from.
        kind: ProviderKind,
        /// The result's launch key.
        id: String,
    },
    /// The tile of this app is being dragged.
    TileDragStarted(String),
    /// It is over this place now, or over none.
    TileDraggedTo(Option<TilePlace>),
    /// It was let go over a group: it goes to where it was dragged to last.
    TileDropped,
    /// The drag has ended, in a drop or not.
    TileDragEnded,
    /// The app-row context menu's `Pin to Start` / `Unpin from Start` item:
    /// puts the app into the [`PinStore`] or takes it out, as the item says, whatever
    /// became of the pin since, and closes the menu.
    SetPinned(String, bool),
    /// Any other pointer button on an app row: inert by design.
    Ignore,
    /// A single-letter jump in the All-apps list (empty query only).
    LetterJump(char),
    /// The power row: `icedtea-session` CLI calls per `launcher::power_argv`,
    /// logout via the compositor quit path.
    Power(PowerAction),
    /// The rail's Files action: open the user's home directory from `$HOME`
    /// through the injected [`LauncherModel::file_open`] seam (the same one a
    /// file result and Open-file-location use); an unset `$HOME` or a failed
    /// open surfaces as a status line.
    OpenHome,
    /// Open the user's folder at this path, from the rail or a search.
    OpenFolder(String),
    /// The rail's Settings action: spawn the settings app through the
    /// existing [`LauncherModel::spawn_settings`] path a settings search
    /// result uses.
    OpenSettings,
    /// The `All apps ›` control: switch the middle content to the A–Z list.
    AllAppsToggled,
    /// The `‹ Back` control: return to the pinned grid.
    BackToPinned,
    /// Open the context menu for a row or tile at the click point.
    ContextMenuOpened {
        /// The row or tile the menu acts on.
        target: MenuTarget,
        /// The click point in the clicked node's **local** border-box space
        /// (what `on_pointer_up_with_button` reports).
        at: (f64, f64),
        /// The clicked node's id (`{prefix}_{id}`): `update` uses it to look
        /// up the node's window-frame border box in
        /// [`LauncherModel::menu_boxes`] and lift `at` into the window frame
        /// the positioner expects.
        node: String,
    },
    /// The keyboard focus moved, which takes over from the arrow keys'
    /// selection: Enter goes to whichever of the two was set last.
    FocusMoved,
    /// The keyboard focus came to the row of an app or a result, which has the selection then:
    /// Tab and the arrow keys go on from the same place.
    RowFocused(Section, ProviderKind, String),
    /// The search box got or lost the keyboard focus.
    SearchFocused(bool),
    /// Dismiss the open context menu (Escape).
    ContextMenuDismissed,
    /// The menu has another size or scale than before.
    SurfaceChanged,
    /// The frame hook has published the pending menu's window-frame box;
    /// `update` folds this into `Cmd::OpenPopup`. It arrives one frame after
    /// `ContextMenuOpened`, which cannot know the clicked node's allocation
    /// (only the loop's `on_frame` hook can see the layout).
    MenuAnchorReady,
    /// Unconditionally unpin an app id from Start. The tile menu's action,
    /// where "Unpin from Start" must not toggle (a tile need not be pinned,
    /// so a toggle would pin it).
    UnpinFromStart(String),
    /// The menu popup surface opened; this is the key Escape and a menu
    /// action must hand back to `Cmd::ClosePopup`.
    MenuPopupOpened(PopupKey),
    /// The compositor dismissed the menu popup (an outside click). The
    /// surface is already gone, so this only drops the model's copy.
    MenuPopupDismissed(PopupKey),
    /// The menu's popup could not be opened, so there is no menu.
    MenuPopupFailed,
    /// The icons [`LauncherModel::open`] asked for.
    IconsResolved(Resolved),
    /// The user's folders, if they are others than the last time.
    FoldersRead(Vec<Folder>),
    /// Something that a menu had opened, this one or one before it, was not.
    OpenFailed(Unseen),
    /// The files to search.
    FilesRead(std::sync::Arc<FilesProvider>),
    /// What the registry has of the menu, which took too long to wait for.
    ConfigCame(std::sync::Arc<Loaded>),
    /// From the store: whether what the menus change can be saved.
    Saving(Saving),
    /// From the store: what was the first is the second now, as a change is dropped or
    /// something else has made one.
    StoreChanged(std::sync::Arc<(LauncherConfig, LauncherConfig)>),
    /// How the power action went that was asked for: well, or what to say of it.
    PowerAnswered(PowerAction, Result<(), String>),
    /// Pin an app id to the taskbar.
    PinToTaskbar(String),
    /// Unpin an app id from the taskbar.
    UnpinFromTaskbar(String),
    /// Open the `.desktop`'s directory through the injected file opener.
    OpenFileLocation(String),
    /// Escape or the Start button toggling shut. No *keyboard* focus-loss
    /// path exists under `Exclusive` on a compliant compositor; a
    /// compositor-driven unmap/kill is covered by the supervisor's
    /// done-channel reap.
    Close,
}

/// Contract §3.1: the inbox carries `LauncherMsg` across a thread, so it
/// must be `Send` — the supervisor thread owns the sender while the App
/// owns the loop.
const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<LauncherMsg>();
};

/// Opens one file result; injected so tests never exec `xdg-open`.
pub type FileOpener = Rc<dyn Fn(&str) -> std::io::Result<()>>;

/// Which middle view the panel shows: the pinned grid + tiles (default),
/// the alphabetical All-apps list, or ranked search results.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Pinned,
    AllApps,
    Results,
}

/// How many apps a derived section lists before it stops.
pub const SECTION_CAP: usize = 6;

/// One derived section in the empty-query `Pinned` view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppSection {
    /// [`Section::Recent`] or [`Section::MostUsed`].
    pub section: Section,
    /// `"Recent"` or `"Most used"`.
    pub title: &'static str,
    /// Member app ids, best first.
    pub ids: Vec<String>,
}

/// What a context menu is about: an app row or a tile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuTarget {
    /// An app row; the id is the app id.
    App { id: String },
    /// A tile; the id is the app id the tile renders.
    Tile { id: String },
    /// The rail's Power button: the flyout of power actions.
    Power,
}

/// The open right-click menu: what it targets and where it was opened.
#[derive(Clone, Debug, PartialEq)]
pub struct ContextMenu {
    /// The row or tile the menu acts on.
    pub target: MenuTarget,
    /// The click point in **window-frame** space, for the popup positioner
    /// (lifted from the handler's node-local point via the frame hook's
    /// published border box).
    pub anchor: (f64, f64),
}

/// The clicked node id plus the node-local click point, awaiting the
/// window-frame border box the frame hook publishes for it.
type MenuPending = Rc<RefCell<Option<(String, (f64, f64))>>>;

/// The app ids pinned to the taskbar, in pin order.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TaskbarPins {
    pinned: Vec<String>,
}

impl TaskbarPins {
    /// Pin `id` to the end when it is not already pinned.
    pub fn pin(&mut self, id: &str) {
        if !self.is_pinned(id) {
            self.pinned.push(id.to_string());
        }
    }

    /// Unpin `id`.
    pub fn unpin(&mut self, id: &str) {
        self.pinned.retain(|existing| existing != id);
    }

    /// Whether `id` is pinned.
    #[must_use]
    pub fn is_pinned(&self, id: &str) -> bool {
        self.pinned.iter().any(|existing| existing == id)
    }

    /// The pinned ids in order.
    #[must_use]
    pub fn ids(&self) -> &[String] {
        &self.pinned
    }
}

/// The launcher's model: the pure core's stores plus the view state.
///
/// `wm` is `Rc`, not `Arc`: like the panel's, it never crosses a thread —
/// `update` runs on the launcher loop's thread, and so does `Cmd::Task`.
pub struct LauncherModel {
    pub(crate) index: DesktopIndex,
    pins: PinStore,
    tiles: TileStore,
    /// The tile that is being dragged, if any. Never persisted. It ends with what may take the
    /// tiles away: a node that is gone hears neither of the drag's end nor that it left.
    tile_drag: Option<TileDrag>,
    recency: RecencyStore,
    query: String,
    /// Which middle view is showing. Never persisted.
    mode: Mode,
    /// The open context menu, if any. Never persisted.
    menu: Option<ContextMenu>,
    /// The live menu popup's key (`PopupEvent::Opened`), so an action or
    /// Escape can close the surface. Never persisted.
    menu_key: Option<PopupKey>,
    /// Whether a context menu is requested or open: the frame hook's gate
    /// (it cannot see the model, so this rides a shared cell — the panel's
    /// `open_popover_cell` pattern). With no menu pending or open the hook
    /// does no work at all.
    menu_open: Rc<Cell<bool>>,
    /// The clicked node id plus the node-local click point, awaiting the
    /// window-frame box the frame hook publishes. Set by `ContextMenuOpened`;
    /// consumed by `MenuAnchorReady`. Never persisted.
    menu_pending: MenuPending,
    /// The pending menu node's window-frame border box, published on demand
    /// by the frame hook ([`menu_frame_hook`]) — not every frame, and never
    /// while no menu is pending or open. `update` reads it to lift the
    /// handler's node-local click point into the window-frame space
    /// [`Positioner::anchor_rect`] needs. `pub` so hermetic gates can seed it
    /// from a laid-out `Probe`.
    pub menu_boxes: Rc<RefCell<HashMap<String, Rect>>>,
    /// The taskbar pin list. Persisted as part of the launcher's config
    /// section: [`LauncherModel::seed`] reads `taskbar_pinned` back and
    /// [`LauncherModel::snapshot`] writes it out.
    taskbar_pins: TaskbarPins,
    /// Whether the search box has the keyboard focus, and so takes text itself.
    search_focused: bool,
    /// The focus came to a row, which the panel is yet to hear of.
    row_focused: bool,
    /// Whether the bar, and so the panel, is at the top of the output: the
    /// shadow's room ([`SHADOW_INSET`]) is then below the panel, not above.
    pub bar_top: bool,
    selected: Option<usize>,
    /// Which pane the selection is in: an app can have a row in several, and
    /// this is the one that is marked and that the arrows move from.
    selected_pane: Section,
    /// The node id of the row that the list was last scrolled to: where a key, or a list
    /// that came, put the selection. The pointer is on a row that is in view.
    shown: Option<String>,
    /// Counts what sets `shown`. Each scrolls to it, though it
    /// may be the row it already was and the list scrolled away since.
    selections: i64,
    /// The terminal apps that need one open in: the compositor's setting, which
    /// this only reads to explain a launch that failed.
    pub terminal: String,
    /// Resolves each scanned app's icon. `None` (unit tests) leaves them all
    /// the generic one.
    pub icons: Option<IconClient>,
    open: bool,
    status: Option<String>,
    /// Logout needs a confirm press: the first `Power(Logout)` arms, and the
    /// flyout's row asks for the second, which quits. Any other message or a
    /// fresh open disarms. Shared with the open flyout, whose view cannot
    /// borrow the model.
    logout_armed: Rc<Cell<bool>>,
    /// XDG dirs rescanned on [`LauncherModel::open`]. `pub` for the
    /// supervisor (production) and hermetic tmpdirs (tests).
    pub dirs: Vec<PathBuf>,
    /// Bounded file index behind the files search provider. `None` (unit
    /// tests) means no file results, and so it is until they were read
    /// ([`LauncherMsg::FilesRead`]).
    pub files: Option<std::sync::Arc<FilesProvider>>,
    /// The user's folders in the rail.
    pub folders: Vec<Folder>,
    /// How long one that is clicked has to say that it is gone.
    folder_answer: std::time::Duration,
    scanned: Option<u64>,
    wm: Rc<dyn CompositorCommands>,
    /// Fires after a close fold (successful launch, Escape): the supervisor
    /// resets the panel's `launcher_open` bit through it.
    pub on_close: Option<Rc<dyn Fn()>>,
    /// How a power action is invoked, on a thread of its own: the session daemon may take
    /// its time. Defaults to [`run_power_command`]; tests override it so no test ever execs
    /// `icedtea-session`.
    power_run: fn(&str, &[&str]) -> std::io::Result<()>,
    /// Where that thread answers, with [`LauncherMsg::PowerAnswered`].
    pub answers: Option<InboxSender<LauncherMsg>>,
    /// The one that is under way, whichever menu it was asked for in, unless it is a lock.
    power: PowerLine,
    /// What was asked for in this one, and is not answered yet, a lock as well.
    asked: Vec<PowerAction>,
    /// Whether what the menus change can be saved.
    saving: Saving,
    /// What was refused of it. Only the next change by the user takes that away.
    refused: Option<Saving>,
    /// How a file result is opened. Defaults to the local `xdg-open` helper
    /// (the power row's pattern); tests inject a recorder so no test execs.
    file_open: FileOpener,
    /// Write-back for the pin/tile/recency stores. Called with
    /// [`LauncherModel::snapshot`] for each pin, and on every close (successful
    /// launch, power action, Escape); `run_surface` points it at the config DB,
    /// so a reopened menu still shows the pins and recency. `None` (unit
    /// tests) means no write-back.
    pub on_persist: Option<Rc<dyn Fn(icedtea_registry_schema::LauncherConfig)>>,
    /// Whether the menu is open without what is stored, which is still to come.
    pub waits_for_pins: bool,
    /// What the stores were when they came from the registry. `None` until then, and what is
    /// done here is added to what is stored. Shared with `on_persist`.
    pub opened: Rc<RefCell<Option<icedtea_registry_schema::LauncherConfig>>>,
}

/// The power action that is under way in this shell, of which there is one at a time, and the
/// menu that is open, which hears how it went.
type PowerLine = std::sync::Arc<std::sync::Mutex<PowerState>>;

#[derive(Default)]
struct PowerState {
    waits_for: Option<PowerAction>,
    answers: Option<InboxSender<LauncherMsg>>,
}

/// Persist what `launcher` has that differs from `opened`, the snapshot of when the menu
/// was opened: most times nothing, as with Escape. Returns the paths that were left as they are,
/// since what is stored there is damaged.
///
/// The old lock/busy retry is gone by construction: the daemon is the sole
/// writer, so a second writer cannot hold the file.
pub fn persist_launcher_config(
    registry: &icedtea_registry::Registry,
    opened: &icedtea_registry_schema::LauncherConfig,
    launcher: &icedtea_registry_schema::LauncherConfig,
) -> Result<Vec<String>, RegistryError> {
    launcher.save_changes(opened, registry)
}

/// The one real power invocation: `program` + `args` is exactly
/// [`power_argv`]'s output (the `icedtea-session` CLI). Both an io failure
/// (binary missing) and a non-zero exit (no session daemon, or logind
/// refusing) are failures, so a refusal surfaces as a launcher status line,
/// never silently.
///
/// A thin adapter over the core's runner; kept under this name so the
/// `power_run` call sites and tests never exec through another path.
// The power row routes through the `icedtea-session` CLI to
// `org.icedtea.Session`; this adapter maps its exit status to a launcher
// result.
fn run_power_command(program: &str, args: &[&str]) -> std::io::Result<()> {
    let (code, why) = core_run_power_command(program, args)?;
    let is = |what: u8| code == Some(i32::from(what));
    if is(0) {
        Ok(())
    } else if is(icedtea_contract::SESSION_CLI_GAVE_UP) {
        Err(std::io::ErrorKind::TimedOut.into())
    } else if is(icedtea_contract::SESSION_CLI_NO_ANSWER) {
        Err(std::io::ErrorKind::WouldBlock.into())
    } else if is(icedtea_contract::SESSION_CLI_EARLIER) {
        Err(std::io::ErrorKind::ResourceBusy.into())
    } else {
        // What the notice says as well.
        Err(std::io::Error::other(why))
    }
}

/// The local file dispatcher's binary name.
const XDG_OPEN_NAME: &str = "xdg-open";

/// The first executable named `name` in `path_env` (a `PATH` value), or `None`.
///
/// Mirrors the power path's `launcher::resolve_on_path`, which is private to
/// the `launcher` module this branch does not own. Empty `PATH` entries (which
/// mean "the current directory") are skipped: a file open must not pick up a
/// binary dropped in the launcher's working directory. Pure over its
/// arguments so the rule is testable without touching the real environment.
pub(crate) fn resolve_on_path(name: &str, path_env: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    std::env::split_paths(path_env?)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

/// Is `path` a regular file with at least one execute bit set?
fn is_executable(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// The `xdg-open` program, resolved once at first use and cached: a `PATH`
/// shadowed or mutated between menu load and click cannot redirect the open
/// (the same reasoning as the power path's `session_cli_program`). Falls back
/// to the bare name when the binary is not installed, so the spawn fails with
/// `NotFound` and surfaces as a launcher status line rather than nothing.
fn xdg_open_program() -> &'static str {
    static RESOLVED: OnceLock<Option<PathBuf>> = OnceLock::new();
    RESOLVED
        .get_or_init(|| resolve_on_path(XDG_OPEN_NAME, std::env::var_os("PATH").as_deref()))
        .as_deref()
        .and_then(std::path::Path::to_str)
        .unwrap_or(XDG_OPEN_NAME)
}

/// Opens one file or folder with the desktop's program for it. The compositor's `SpawnApp` takes an
/// app id and no path, so `xdg-open` does it.
fn xdg_open(opener: Opener) -> FileOpener {
    Rc::new(move |path| opener.open(xdg_open_program(), path))
}

/// Which pane a row belongs to. One app may have a row in each, and the focus and the
/// selection are on one of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Pinned,
    Tiled,
    Recent,
    MostUsed,
    /// The list of all apps, on the home view and the A–Z one, or all results.
    All,
}

impl Section {
    /// What the node ids of its apps' rows begin with.
    fn prefix(self) -> &'static str {
        match self {
            Section::Pinned => "pinned",
            Section::Tiled => "tile",
            Section::Recent => "section_recent",
            Section::MostUsed => "section_most_used",
            Section::All => "app",
        }
    }
}

impl LauncherModel {
    #[must_use]
    pub fn new(wm: Rc<dyn CompositorCommands>) -> Self {
        Self {
            index: DesktopIndex::default(),
            pins: PinStore::default(),
            tiles: TileStore::default(),
            tile_drag: None,
            recency: RecencyStore::default(),
            query: String::new(),
            mode: Mode::Pinned,
            menu: None,
            menu_key: None,
            menu_open: Rc::new(Cell::new(false)),
            menu_pending: Rc::new(RefCell::new(None)),
            menu_boxes: Rc::new(RefCell::new(HashMap::new())),
            taskbar_pins: TaskbarPins::default(),
            search_focused: false,
            row_focused: false,
            bar_top: false,
            selected: None,
            selected_pane: Section::All,
            shown: None,
            selections: 0,
            terminal: DEFAULT_TERMINAL.to_string(),
            icons: None,
            open: false,
            status: None,
            logout_armed: Rc::default(),
            dirs: default_dirs(),
            files: None,
            folders: Vec::new(),
            folder_answer: CLICK_ANSWER,
            scanned: None,
            wm,
            on_close: None,
            power_run: run_power_command,
            answers: None,
            power: PowerLine::default(),
            asked: Vec::new(),
            saving: Saving::default(),
            refused: None,
            file_open: xdg_open(Opener::default()),
            on_persist: None,
            waits_for_pins: false,
            opened: Rc::default(),
        }
    }

    /// Take what the registry has. What was pinned before it came is kept beside it, and is
    /// a change to it.
    pub fn config_came(&mut self, loaded: &Loaded) {
        self.keep_selection(|menu| {
            let early = menu.snapshot();
            menu.reset(&loaded.launcher);
            let mut joined = menu.snapshot();
            joined.join(&early);
            menu.seed(&joined);
        });
        self.waits_for_pins = false;
        if let Some(terminal) = &loaded.terminal {
            self.terminal.clone_from(terminal);
        }
        self.persist();
        self.hear_of_saving(loaded.saving.clone());
    }

    fn hear_of_saving(&mut self, saving: Saving) {
        if matches!(saving, Saving::Refused(_)) {
            self.refused = Some(saving);
            // There is nothing left of that.
            self.saving = Saving::Works;
        } else {
            self.saving = saving;
        }
    }

    /// Have each part that is still as it was `before` as it is `stored`. What was changed here
    /// since is on its way there.
    fn store_changed(&mut self, before: &LauncherConfig, stored: &LauncherConfig) {
        let mut now = self.snapshot();
        for take in LauncherConfig::PARTS {
            let mut same = now.clone();
            take(&mut same, before);
            if same == now {
                take(&mut now, stored);
            }
        }
        self.keep_selection(|menu| menu.reset(&now));
    }

    /// Start over from `config`, which is in the registry.
    fn reset(&mut self, config: &LauncherConfig) {
        self.pins = PinStore::default();
        self.tiles = TileStore::default();
        self.recency = RecencyStore::default();
        self.taskbar_pins = TaskbarPins::default();
        self.seed(config);
        *self.opened.borrow_mut() = Some(self.snapshot());
    }

    /// Do `change`, which may put the rows in another order, and leave selected what is, or
    /// another copy of it if that one is gone. If nothing is, and the focus is on a button, that
    /// stays so: Enter is the button's.
    fn keep_selection(&mut self, change: impl FnOnce(&mut Self)) {
        // What Enter opens, which the user has seen by now.
        let before = self.results();
        let selected = self.selected.and_then(|i| before.get(i));
        let is_top_hit = selected.is_none();
        let opens = selected.or_else(|| self.top_hit(&before));
        let opens = opens.map(|result| (result.kind, result.id.clone()));
        let tiles = self.tiles.clone();
        change(self);
        if self.tiles != tiles {
            self.tile_drag = None;
        }
        // The rows may be in another order now.
        let is_it = |it: &SearchResult| Some((it.kind, it.id.clone())) == opens;
        let now = self.results().iter().position(is_it);
        let is_ours = |at: &usize| !is_top_hit || self.search_focused && *at != 0;
        self.selected = now.filter(is_ours);
        self.settle();
        self.show_selected();
    }

    /// Do `change`, which came by itself and may put other rows into the results of a search.
    fn news(&mut self, change: impl FnOnce(&mut Self)) -> Cmd<LauncherMsg> {
        if self.query.trim().is_empty() {
            change(self);
            return Cmd::None;
        }
        self.keep_selection(change);
        self.refocus()
    }

    /// Have the selection on a row that there is: that of the same app elsewhere if its own is
    /// gone. All of them are in the last section.
    fn settle(&mut self) {
        let lines = self.lines(&self.results());
        if let Some((line, _)) = place(self, &lines) {
            self.selected_pane = lines[line].pane;
        }
    }

    /// Scroll to the selection, if there is one.
    fn show_selected(&mut self) {
        self.shown = selected_node_id(self, &self.results());
        self.selections += 1;
    }

    /// Nothing of another list is selected, nor is there anything to scroll to.
    fn deselect(&mut self) {
        self.selected = None;
        self.shown = None;
    }

    /// Have the focus on the selection again after the rows were made anew, if it was: in the
    /// search box or a menu it stays.
    fn refocus(&self) -> Cmd<LauncherMsg> {
        match self.search_focused || self.menu.is_some() {
            true => Cmd::None,
            false => self.focus_selected(),
        }
    }

    /// Seed the pin/tile/recency stores from the persisted config (read
    /// path; the write-back is [`LauncherModel::close`] → `on_persist` →
    /// [`persist_launcher_config`], wired in `run_surface`).
    pub fn seed(&mut self, config: &icedtea_registry_schema::LauncherConfig) {
        for id in &config.pinned {
            self.pins.pin(id);
        }
        for group in &config.tile_groups {
            // `size` is hand-editable redb: a 0 must never persist into the
            // store. One too large is only cut down for the layout
            // ([`tile_span`]), so what the user wrote is still there.
            self.tiles
                .ingest(&group.name, &group.ids, group.size.max(1));
        }
        self.recency.restore(&config.recency);
        for id in &config.taskbar_pinned {
            self.taskbar_pins.pin(id);
        }
    }

    /// Open (or re-open) the menu: fingerprint-gated rescan, then a blank query,
    /// no selection, no status. Steady-state opens read no file: the rescan
    /// runs only when [`fingerprint`] moved (spec §Index). The icons are those
    /// last known, until [`LauncherMsg::IconsResolved`].
    pub fn open(&mut self) {
        let current = Some(fingerprint(&self.dirs));
        if self.scanned != current {
            let entries = DesktopIndex::scan(&self.dirs);
            if entries.is_empty() {
                // Nothing parseable came back: say how many `.desktop`
                // files the scan read, so an empty menu points at its
                // cause (no files vs. all files skipped) instead of
                // silence. Rare path only — no extra walk otherwise.
                let scanned = desktop_paths(&self.dirs).len();
                tracing::debug!(
                    scanned,
                    "launcher scan yielded 0 apps; all files skipped or no .desktop files present"
                );
            }
            self.index = DesktopIndex::from_entries(entries);
            self.scanned = current;
        }
        if let Some(icons) = &self.icons {
            self.index.set_icons(|id| icons.known(id));
            let apps = self.index.apps().iter().map(|app| app.id.clone());
            icons.ask(apps.collect(), true);
        }
        self.query.clear();
        self.mode = Mode::Pinned;
        self.tile_drag = None;
        self.deselect();
        self.status = None;
        self.hear_of_power();
        self.logout_armed.set(false);
        self.open = true;
    }

    /// This menu is the one to hear of the power action that is under way.
    fn hear_of_power(&self) {
        let mut power = self.power.lock().unwrap_or_else(|e| e.into_inner());
        power.answers.clone_from(&self.answers);
    }

    /// The power action that is under way, if one is.
    fn power_waits_for(&self) -> Option<PowerAction> {
        let power = self.power.lock().unwrap_or_else(|e| e.into_inner());
        power.waits_for
    }

    /// What there is to say: how the last thing went that was done here, or else what is so now.
    #[must_use]
    pub fn status_line(&self) -> Option<String> {
        let waits_for = self.asked.last().copied();
        let waits_for = waits_for.or_else(|| self.power_waits_for());
        let status = self.status.clone();
        status
            .or_else(|| waits_for.map(power_waiting_message))
            .or_else(|| self.refused.as_ref().unwrap_or(&self.saving).text())
    }

    /// The current filtered app list: the matcher over name + keywords +
    /// exec basename, adaptive-recency as tiebreak. Empty query returns
    /// every app in index order. Feeds the pinned rail and the tiles pane,
    /// which stay apps-only.
    fn filtered(&self) -> Vec<&DesktopEntry> {
        Matcher::new(&self.index)
            .with_recency(&self.recency)
            .rank(&self.query)
    }

    /// Which middle view is showing.
    #[must_use]
    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// The open context menu, if any.
    #[must_use]
    pub fn menu(&self) -> Option<&ContextMenu> {
        self.menu.as_ref()
    }

    /// Close the context menu and, if its popup is live, ask the toolkit to
    /// tear the surface down. App-initiated closes (Escape, a menu action)
    /// go through here; a compositor dismissal has already destroyed the
    /// surface and clears the key itself
    /// ([`LauncherMsg::MenuPopupDismissed`]), so this is then a no-op.
    fn close_menu(&mut self) -> Cmd<LauncherMsg> {
        self.menu = None;
        self.menu_pending.borrow_mut().take();
        self.menu_open.set(false);
        match self.menu_key.take() {
            Some(key) => Cmd::ClosePopup(key),
            None => Cmd::None,
        }
    }

    /// The taskbar pin list.
    #[must_use]
    pub fn taskbar_pins(&self) -> &TaskbarPins {
        &self.taskbar_pins
    }

    /// The empty-query sections: the most recently recorded apps, then the
    /// highest adaptive scores. Empty when nothing has been recorded, so a
    /// fresh install shows no headers.
    #[must_use]
    pub fn sections(&self) -> Vec<AppSection> {
        if self.recency.is_empty() {
            return Vec::new();
        }
        // Recency outlives an uninstall; a section lists what can be launched.
        let mut snapshot = self.recency.snapshot();
        snapshot.retain(|id, _| self.index.find(id).is_some());
        if snapshot.is_empty() {
            return Vec::new();
        }
        let mut recent: Vec<(String, u64)> = snapshot
            .iter()
            .map(|(id, (_, seen))| (id.clone(), *seen))
            .collect();
        recent.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let mut used: Vec<(String, u64)> = snapshot
            .keys()
            .map(|id| (id.clone(), self.recency.adaptive_score(id)))
            .collect();
        used.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        vec![
            AppSection {
                section: Section::Recent,
                title: "Recent",
                ids: recent
                    .into_iter()
                    .take(SECTION_CAP)
                    .map(|(id, _)| id)
                    .collect(),
            },
            AppSection {
                section: Section::MostUsed,
                title: "Most used",
                ids: used
                    .into_iter()
                    .take(SECTION_CAP)
                    .map(|(id, _)| id)
                    .collect(),
            },
        ]
    }

    /// The A–Z index over the whole app list: ids bucketed by the uppercased
    /// first character of the display name, letters ascending with a
    /// non-alphabetic `'#'` bucket last, by name within a letter.
    ///
    /// `char::is_alphabetic`, not `is_ascii_alphabetic`: the spec's
    /// non-alphabetic bucket is about letters, so "Émile" belongs under `'É'`,
    /// not `'#'`. The uppercase of a character can expand to several (`'ß'` →
    /// `"SS"`), so only its first character names the bucket.
    #[must_use]
    pub fn alphabet(&self) -> Vec<(char, Vec<String>)> {
        let mut buckets: Vec<(char, Vec<String>)> = Vec::new();
        let mut apps: Vec<&DesktopEntry> = self.index.apps().iter().collect();
        // Stable, so equal names keep the index's id order.
        apps.sort_by_cached_key(|app| app.name.to_lowercase());
        for app in apps {
            let letter = app
                .name
                .chars()
                .next()
                .filter(|c| c.is_alphabetic())
                .map_or('#', |c| c.to_uppercase().next().unwrap_or(c));
            match buckets.iter_mut().find(|(c, _)| *c == letter) {
                Some((_, ids)) => ids.push(app.id.clone()),
                None => buckets.push((letter, vec![app.id.clone()])),
            }
        }
        buckets.sort_by(|a, b| {
            // `'#'` is not alphabetic, so it sorts before letters by default;
            // map it past 'Z' explicitly so it lands last.
            let rank = |c: char| if c == '#' { char::MAX } else { c };
            rank(a.0).cmp(&rank(b.0))
        });
        buckets
    }

    /// The ranked result list the All pane renders and the keyboard selection
    /// indexes: every app in index order on an empty query, otherwise apps +
    /// settings + files merged by [`rank_results`]. The app subset keeps
    /// [`Matcher`]'s order, so the empty-query view is unchanged from the
    /// apps-only launcher.
    fn results(&self) -> Vec<SearchResult> {
        if self.query.trim().is_empty() {
            return self
                .index
                .apps()
                .iter()
                .map(|app| SearchResult {
                    kind: ProviderKind::App,
                    id: app.id.clone(),
                    title: app.name.clone(),
                    subtitle: Some(app.display_exec()),
                    score: 0,
                    weight: self.recency.adaptive_score(&app.id),
                })
                .collect();
        }
        let mut results = AppsProvider {
            index: &self.index,
            recency: &self.recency,
        }
        .search(&self.query);
        results.extend(SettingsProvider.search(&self.query));
        results.extend(FoldersProvider(&self.folders).search(&self.query));
        if let Some(files) = &self.files {
            results.extend(files.search(&self.query));
        }
        rank_results(results)
    }

    /// The lines of tiles on show, in visual order: the pinned apps', then each
    /// tile group's, packed as [`pack_tiles`] packs them.
    fn tile_lines(&self, results: &[SearchResult]) -> Vec<Line> {
        let app = |id: &str| {
            results
                .iter()
                .position(|result| result.kind == ProviderKind::App && result.id == id)
        };
        let pinned = results
            .iter()
            .enumerate()
            .filter(|(_, result)| {
                result.kind == ProviderKind::App && self.pins.is_pinned(&result.id)
            })
            .map(|(i, _)| i)
            .collect::<Vec<_>>();
        let mut lines = grid_lines(Section::Pinned, 1, &pinned);
        for group in self.tiles.groups() {
            let members: Vec<usize> = group.ids.iter().filter_map(|id| app(id)).collect();
            lines.extend(grid_lines(Section::Tiled, group.size, &members));
        }
        lines
    }

    /// The keyboard's map of the view: every line a selection can be on, in
    /// visual order. The tiles come first, then the sections and the All pane, lists with one
    /// row a line. With nothing pinned the All pane is tiles itself ([`all_tiles`]), and
    /// comes before the sections. An
    /// app can be in several panes at once, so one result index may have
    /// several places; the pane tells them apart.
    fn lines(&self, results: &[SearchResult]) -> Vec<Line> {
        let list = |pane: Section, rows: &mut dyn Iterator<Item = usize>| -> Vec<Line> {
            rows.map(|i| Line {
                pane,
                grid: false,
                cells: vec![(0, i)],
            })
            .collect()
        };
        if self.mode() == Mode::AllApps {
            // One pane, in the order the A–Z list shows it.
            return list(
                Section::All,
                &mut self
                    .alphabet()
                    .iter()
                    .flat_map(|(_, ids)| ids)
                    .filter_map(|id| results.iter().position(|result| &result.id == id)),
            );
        }
        let mut lines = self.tile_lines(results);
        let tiled = self.mode() == Mode::Pinned && lines.is_empty();
        if tiled {
            let all: Vec<usize> = (0..results.len()).collect();
            lines = grid_lines(Section::All, 1, &all);
        }
        if self.query.trim().is_empty() {
            for AppSection { section, ids, .. } in self.sections() {
                let at = |id: &String| results.iter().position(|result| &result.id == id);
                lines.extend(list(section, &mut ids.iter().filter_map(at)));
            }
        }
        if !tiled {
            lines.extend(list(Section::All, &mut (0..results.len())));
        }
        lines
    }

    /// Whether the Pinned view has a tile to show: a pinned app, or a member
    /// of a tile group. A pin whose app is gone is not one.
    fn has_tiles(&self, results: &[SearchResult]) -> bool {
        !self.tile_lines(results).is_empty()
    }

    /// Activate one result by kind: an app launches, a settings page asks the
    /// compositor for the settings app, a file opens through the injected
    /// opener (`xdg-open` in production).
    fn activate(&mut self, kind: ProviderKind, id: &str) -> Cmd<LauncherMsg> {
        match kind {
            ProviderKind::App => self.launch(id),
            ProviderKind::Settings => self.spawn_settings(id),
            ProviderKind::File if self.folder(id).is_some() => self.open_folder(id),
            ProviderKind::File => self.open_file(id),
        }
    }

    /// Launch one app id: `spawn_app` on success records recency and closes;
    /// on failure (or an unknown id) a status line explains, and the menu
    /// stays open.
    fn launch(&mut self, id: &str) -> Cmd<LauncherMsg> {
        let Some(entry) = self.index.find(id) else {
            self.status = Some(format!("Unknown application: {id}"));
            return Cmd::None;
        };
        if self.wm.spawn_app(id) {
            self.recency.record(id);
            return self.close();
        }
        self.status = Some(match self.missing_terminal(entry) {
            Some(terminal) => format!(
                "{} needs a terminal, and {terminal} is not installed",
                entry.name
            ),
            None => format!("Could not launch {}", entry.name),
        });
        Cmd::None
    }

    /// The terminal the compositor tried to open `entry` in, when that not
    /// being there is why it did not start.
    fn missing_terminal(&self, entry: &DesktopEntry) -> Option<String> {
        if !entry.terminal || !entry.launchable() {
            return None;
        }
        let (program, _) = terminal_argv(&self.terminal)?;
        (!try_exec_resolves(&program)).then_some(program)
    }

    /// Open the settings app through the compositor, on this page, or on none in particular for
    /// an empty name. A failure keeps the menu open and says so.
    fn spawn_settings(&mut self, page: &str) -> Cmd<LauncherMsg> {
        let label = SETTINGS_PAGES
            .iter()
            .find(|it| it.name == page)
            .map(|it| format!("Settings · {}", it.title))
            .unwrap_or_else(|| "Settings".to_string());
        if self.wm.open_settings(page) {
            return self.close();
        }
        self.status = Some(format!("Could not launch {label}"));
        Cmd::None
    }

    /// Open one file path through the injected opener; success closes, an io
    /// failure surfaces the cause as a status line.
    fn open_file(&mut self, path: &str) -> Cmd<LauncherMsg> {
        match (self.file_open)(path) {
            Ok(()) => self.close(),
            Err(err) => {
                // What is not found is never `path`, which it is for the program to look for.
                self.status = Some(match err.kind() {
                    std::io::ErrorKind::NotFound => {
                        format!("{XDG_OPEN_NAME}, which opens files and folders, is not installed")
                    }
                    _ => format!("Could not open {path}: {err}"),
                });
                Cmd::None
            }
        }
    }

    /// The rail's Files action: open the user's home directory through the
    /// same [`LauncherModel::file_open`] seam a file result uses (spec §1).
    /// `$HOME` is read at fold time; unset or empty is a status line, never a
    /// silent no-op, and a failed open surfaces the cause the same way.
    fn open_home(&mut self) -> Cmd<LauncherMsg> {
        match home_from_env(std::env::var("HOME")) {
            Some(home) => self.open_file(&home),
            None => {
                self.status = Some("Could not open Files: HOME is not set".to_string());
                Cmd::None
            }
        }
    }

    /// The user's folder at `path`, if that is one.
    fn folder(&self, path: &str) -> Option<&Folder> {
        self.folders.iter().find(|folder| folder.path == path)
    }

    /// Open one of the user's folders like Files. One that is gone since the menu was opened is a
    /// status line: the opener would say so to nobody.
    fn open_folder(&mut self, path: &str) -> Cmd<LauncherMsg> {
        if let Some(err) = why_gone(path, self.folder_answer) {
            self.status = Some(format!("Could not open {path}: {err}"));
            return Cmd::None;
        }
        self.open_file(path)
    }

    /// The rail's Settings action: the shared [`LauncherModel::spawn_settings`]
    /// path a settings search result takes (spec §1). No page: the rail has no
    /// specific settings page to target, so Settings opens on its default page.
    fn open_settings(&mut self) -> Cmd<LauncherMsg> {
        self.spawn_settings("")
    }

    /// Open the directory holding `id`'s `.desktop` file, through the same
    /// `file_open` seam a file result uses (`xdg-open` opens a directory
    /// exactly as it opens a file). An unknown id is a status line, never a
    /// panic, and never a silent no-op.
    ///
    /// It is the copy the menu shows. An app that is hidden is not in the
    /// index, and reports like an unknown id.
    fn open_file_location(&mut self, id: &str) -> Cmd<LauncherMsg> {
        let found = entry::find(id, &self.dirs).filter(|(_, entry)| entry.shown());
        let Some((path, _)) = found else {
            self.status = Some(format!("No .desktop file for {id}"));
            return Cmd::None;
        };
        let dir = path
            .parent()
            .map(|parent| parent.to_string_lossy().into_owned())
            .unwrap_or_default();
        // Closes on success, like any other open: this surface holds the
        // keyboard exclusively, so the file manager could not be typed in.
        self.open_file(&dir)
    }

    /// Write back what the user has just changed. The store says so if it refuses this as well.
    fn save(&mut self) {
        self.refused = None;
        self.persist();
    }

    /// Write back what was done so far. The session may end with the menu still open.
    ///
    /// Not before there is what is stored: what is done here is added to that, once.
    fn persist(&self) {
        if self.opened.borrow().is_some()
            && let Some(persist) = &self.on_persist
        {
            persist(self.snapshot());
        }
    }

    /// The pin/tile/recency stores as one persistable config section: what
    /// [`LauncherModel::close`] hands to `on_persist`, and what
    /// [`LauncherModel::seed`] reads back on the next open.
    pub fn snapshot(&self) -> icedtea_registry_schema::LauncherConfig {
        icedtea_registry_schema::LauncherConfig {
            pinned: self.pins.pinned().to_vec(),
            tile_groups: self
                .tiles
                .groups()
                .iter()
                .map(|group| icedtea_registry_schema::TileGroup {
                    name: group.name.clone(),
                    ids: group.ids.clone(),
                    size: group.size,
                })
                .collect(),
            recency: self.recency.snapshot(),
            taskbar_pinned: self.taskbar_pins.ids().to_vec(),
        }
    }

    /// Dismiss the menu and leave the loop; the panel learns through
    /// `on_close` (a `Cmd::Task`: the loop runs it after the fold, before
    /// `Quit` takes effect — `Cmd::flatten` preserves the order).
    ///
    /// The close also writes the stores back through `on_persist` first,
    /// so pin/unpin + recency mutations reach `Config::save` even when the
    /// menu shuts without a launch (Escape, power action).
    fn close(&mut self) -> Cmd<LauncherMsg> {
        self.open = false;
        self.menu = None;
        // Symmetry with `close_menu`: a closed launcher holds no live popup
        // key, no pending anchor and no open menu gate. The surface dies with
        // the window, but the model stays truthful.
        self.menu_key = None;
        self.menu_pending.borrow_mut().take();
        self.menu_open.set(false);
        // Once: another `Close` may be in the queue, and without the stored settings what was
        // done here would be added to them again.
        if let Some(persist) = self.on_persist.take() {
            persist(self.snapshot());
        }
        match self.on_close.clone() {
            Some(notify) => Cmd::Batch(vec![Cmd::Task(Rc::new(move || notify())), Cmd::Quit]),
            None => Cmd::Quit,
        }
    }

    /// The result Enter opens when none is selected, and the one row marked as
    /// such then: the best match of a search. Without a search nothing ranks one app
    /// over another, so there is none, on the home view or the A–Z list.
    fn top_hit<'a>(&self, results: &'a [SearchResult]) -> Option<&'a SearchResult> {
        let is_selected = self.selected.is_some_and(|i| i < results.len());
        results
            .first()
            .filter(|_| self.mode() == Mode::Results && !is_selected)
    }

    /// Launch the selection, else the [`top_hit`](Self::top_hit); nothing when
    /// there is neither. A stale selection (list shrank under it) falls back
    /// to the top hit rather than launching nothing. Works over the merged
    /// result list, so Enter on a settings or file result opens that too.
    fn launch_selected(&mut self) -> Cmd<LauncherMsg> {
        let results = self.results();
        let Some(result) = self
            .selected
            .and_then(|i| results.get(i))
            .or_else(|| self.top_hit(&results))
        else {
            return Cmd::None;
        };
        let (kind, id) = (result.kind, result.id.clone());
        self.activate(kind, &id)
    }
}

/// `$HOME` when the environment holds a non-empty path. Pure over the
/// environment lookup so the unset/empty rule is testable without mutating
/// the process environment.
fn home_from_env(var: Result<String, std::env::VarError>) -> Option<String> {
    var.ok().filter(|home| !home.is_empty())
}

/// Sequence two commands, dropping the empty half: a menu action's own
/// command (a launch, a file open) runs before its popup close.
fn followed_by(first: Cmd<LauncherMsg>, second: Cmd<LauncherMsg>) -> Cmd<LauncherMsg> {
    match (first, second) {
        (Cmd::None, second) => second,
        (first, Cmd::None) => first,
        (first, second) => Cmd::Batch(vec![first, second]),
    }
}

/// Fold one message. Outbound commands leave as `Cmd` (the loop runs them
/// after the fold); the one exception is [`CompositorCommands::spawn_app`],
/// called synchronously because the fold needs its bool to decide between
/// recency-plus-close and the status line (Task 6's e2e pins exactly this:
/// `Enter → spawn_app(entry.id) → on true, record recency + close`). The
/// proxy maps every bus failure to `false`, never a panic, so the fold
/// never blocks longer than a local D-Bus round trip.
pub fn update(m: &mut LauncherModel, msg: LauncherMsg) -> Cmd<LauncherMsg> {
    // A logout press arms; anything else the user does disarms, so a stale
    // arming can never surprise a later menu. A moved
    // focus and the search box's echo are not something the user did.
    let incidental = match &msg {
        LauncherMsg::FocusMoved
        | LauncherMsg::LookChanged
        | LauncherMsg::RowFocused(..)
        | LauncherMsg::SearchFocused(_)
        | LauncherMsg::IconsResolved(_)
        | LauncherMsg::FoldersRead(_)
        | LauncherMsg::FilesRead(_)
        | LauncherMsg::OpenFailed(_)
        | LauncherMsg::ConfigCame(_)
        | LauncherMsg::Saving(_)
        | LauncherMsg::StoreChanged(_)
        | LauncherMsg::PowerAnswered(..) => true,
        LauncherMsg::SearchChanged(query) => *query == m.query,
        _ => false,
    };
    if !incidental && !matches!(&msg, LauncherMsg::Power(PowerAction::Logout)) {
        m.logout_armed.set(false);
    }
    match msg {
        LauncherMsg::LookChanged => Cmd::None,
        // The search box reports an edit twice, at once and debounced. The
        // echo must not undo what was done in between: a selection, or a
        // switch to the A–Z list.
        LauncherMsg::SearchChanged(query) if query == m.query => Cmd::None,
        LauncherMsg::SearchChanged(query) => {
            // Spec §2: `Results` is entered whenever the query is non-empty
            // and left when it clears, so the `All apps ›` toggle (Pinned
            // only) is never offered mid-search.
            m.mode = if query.trim().is_empty() {
                Mode::Pinned
            } else {
                Mode::Results
            };
            m.query = query;
            m.tile_drag = None;
            m.deselect();
            Cmd::None
        }
        LauncherMsg::Typed(text) => {
            let query = format!("{}{text}", m.query);
            let _ = update(m, LauncherMsg::SearchChanged(query));
            Cmd::FocusId("launcher_search".to_string())
        }
        LauncherMsg::SearchActivated | LauncherMsg::ActivateSelected => m.launch_selected(),
        LauncherMsg::MoveUp | LauncherMsg::MoveDown => {
            move_vertical(m, matches!(msg, LauncherMsg::MoveUp))
        }
        LauncherMsg::MoveLeft | LauncherMsg::MoveRight => {
            move_across(m, matches!(msg, LauncherMsg::MoveRight))
        }
        LauncherMsg::ActivateResult { kind, id } => {
            // A menu's Open item folds this too: a failed launch must still
            // dismiss the menu it came from.
            let activate = m.activate(kind, &id);
            followed_by(activate, m.close_menu())
        }
        LauncherMsg::TileDragStarted(source) => {
            m.tile_drag = Some(TileDrag {
                source,
                place: None,
            });
            Cmd::None
        }
        LauncherMsg::TileDraggedTo(place) => {
            if let Some(drag) = &mut m.tile_drag {
                drag.place = place;
            }
            Cmd::None
        }
        LauncherMsg::TileDropped => {
            if let Some(drag) = m.tile_drag.take()
                && let Some((target, is_after)) = drag.target()
                && m.tiles.place(&drag.source, target, is_after)
            {
                m.save();
            }
            Cmd::None
        }
        LauncherMsg::TileDragEnded => {
            m.tile_drag = None;
            Cmd::None
        }
        LauncherMsg::SetPinned(id, is_pinned) => {
            if is_pinned {
                m.pins.pin(&id);
            } else {
                m.pins.unpin(&id);
            }
            m.settle();
            m.save();
            m.close_menu()
        }
        // The tile menu's action. A tile lives in the `TileStore`, not the
        // `PinStore`, so it is the tile that goes; the app's own pin, if it
        // has one, stays. A target the index
        // no longer holds has vanished: the spec's error-handling promises a
        // status line (and the menu still closes).
        LauncherMsg::UnpinFromStart(id) => {
            if m.index.find(&id).is_none() {
                m.status = Some(format!("Unknown application: {id}"));
            } else {
                m.tiles.remove(&id);
                m.tile_drag = None;
                m.settle();
                m.save();
            }
            m.close_menu()
        }
        LauncherMsg::AllAppsToggled => {
            m.mode = Mode::AllApps;
            m.query.clear();
            m.tile_drag = None;
            m.deselect();
            Cmd::None
        }
        LauncherMsg::BackToPinned => {
            m.mode = Mode::Pinned;
            m.tile_drag = None;
            // It named a row of the list being left.
            m.deselect();
            Cmd::None
        }
        LauncherMsg::ContextMenuOpened { target, at, node } => {
            // A reopen over a live popup closes it first: `Window::open_popup`
            // parents to the topmost, so an unchecked reopen would orphan the
            // old surface.
            let close_old = match m.menu_key.take() {
                Some(key) => Cmd::ClosePopup(key),
                None => Cmd::None,
            };
            // The popup cannot open yet: the handler's point is node-local,
            // and the clicked node's window-frame box is something only the
            // loop's `on_frame` hook can look up. Record the request (the gate
            // cell makes the hook publish on demand) and open from
            // `MenuAnchorReady` next frame.
            m.menu = Some(ContextMenu { target, anchor: at });
            *m.menu_pending.borrow_mut() = Some((node, at));
            m.menu_open.set(true);
            // The reopened menu gets a fresh key from the toolkit's `Opened`.
            m.menu_key = None;
            close_old
        }
        LauncherMsg::SearchFocused(focused) => {
            m.search_focused = focused;
            Cmd::None
        }
        LauncherMsg::FocusMoved => {
            if !std::mem::take(&mut m.row_focused) {
                m.selected = None;
            }
            Cmd::None
        }
        LauncherMsg::RowFocused(pane, kind, id) => {
            let results = m.results();
            let mut results = results.iter();
            m.selected = results.position(|result| result.kind == kind && result.id == id);
            m.selected_pane = pane;
            m.row_focused = true;
            Cmd::None
        }
        LauncherMsg::ContextMenuDismissed => m.close_menu(),
        // What it is for is somewhere else now, and it was placed on the screen as that was.
        LauncherMsg::SurfaceChanged => m.close_menu(),
        LauncherMsg::MenuAnchorReady => {
            // The hook published the pending node's box (or an empty map when
            // it is not laid out). Open only for a still-pending menu: an
            // action, Escape or the compositor may have closed it while the
            // anchor was being resolved. The pending request is dropped either
            // way, so a stale `MenuAnchorReady` cannot leave one behind.
            if m.menu.is_none() || m.menu_key.is_some() {
                m.menu_pending.borrow_mut().take();
                return Cmd::None;
            }
            let Some((node, at)) = m.menu_pending.borrow_mut().take() else {
                return Cmd::None;
            };
            let anchor = m.menu_boxes.borrow().get(&node).map_or_else(
                || {
                    tracing::warn!(%node, "no published menu box; anchoring to the local point");
                    at
                },
                |row| menu_anchor_point(*row, at),
            );
            if let Some(menu) = m.menu.as_mut() {
                menu.anchor = anchor;
            }
            // The menu body cannot borrow the model inside the popup closure
            // (the loop re-runs the closure each frame), so snapshot the
            // target + pin state now and hand the closure that owned copy --
            // the same approach the clipboard popover's rows use.
            let snapshot = menu_snapshot(m);
            let anchor_rect = Rect {
                x: anchor.0 as f32,
                y: anchor.1 as f32,
                width: 1.0,
                height: 1.0,
            };
            let rows = menu_body(snapshot.as_ref()).children.len();
            Cmd::OpenPopup {
                anchor: PopupAnchorPoint::Rect(anchor_rect),
                positioner: Positioner::menu(anchor_rect, (MENU_WIDTH, menu_height(rows))),
                view: Rc::new(move || menu_body(snapshot.as_ref())),
            }
        }
        LauncherMsg::MenuPopupOpened(key) => {
            // The menu may have been closed, or asked for elsewhere, between
            // `MenuAnchorReady` and the popup opening: then this is not it.
            if m.menu.is_none() || m.menu_pending.borrow().is_some() {
                return Cmd::ClosePopup(key);
            }
            m.menu_key = Some(key);
            Cmd::None
        }
        LauncherMsg::MenuPopupFailed => {
            // Not if another menu has been asked for since: its own popup may
            // well open.
            if m.menu_pending.borrow().is_none() {
                let _ = m.close_menu();
            }
            Cmd::None
        }
        LauncherMsg::MenuPopupDismissed(key) => {
            // The compositor already destroyed the surface; only drop the
            // model's copy, and only for the key it still holds -- a stale
            // dismissal for a replaced popup must not close the live one.
            if m.menu_key == Some(key) {
                m.menu_key = None;
                m.menu = None;
                m.menu_pending.borrow_mut().take();
                m.menu_open.set(false);
            }
            Cmd::None
        }
        LauncherMsg::IconsResolved(found) => {
            m.index.set_icons(|id| found.icon(id));
            Cmd::None
        }
        LauncherMsg::FoldersRead(folders) => m.news(|m| m.folders = folders),
        LauncherMsg::OpenFailed(failure) => {
            // One that closes shows nothing, and leaves it for a notification.
            if m.open
                && let Some(line) = failure.show()
            {
                m.status = Some(line);
            }
            Cmd::None
        }
        LauncherMsg::FilesRead(files) => m.news(|m| m.files = Some(files)),
        LauncherMsg::PinToTaskbar(id) => {
            m.taskbar_pins.pin(&id);
            m.save();
            m.close_menu()
        }
        LauncherMsg::UnpinFromTaskbar(id) => {
            m.taskbar_pins.unpin(&id);
            m.save();
            m.close_menu()
        }
        LauncherMsg::OpenFileLocation(id) => {
            let open = m.open_file_location(&id);
            followed_by(open, m.close_menu())
        }
        LauncherMsg::Ignore => Cmd::None,
        LauncherMsg::LetterJump(letter) => {
            if !m.query.trim().is_empty() {
                return Cmd::None;
            }
            let needle = letter.to_lowercase().to_string();
            // The first one on screen, not in the index.
            let first = m
                .alphabet()
                .into_iter()
                .flat_map(|(_, ids)| ids)
                .find(|id| {
                    m.index
                        .find(id)
                        .is_some_and(|app| app.name.to_lowercase().starts_with(&needle))
                });
            let at = first.and_then(|id| m.filtered().iter().position(|app| app.id == id));
            if at.is_none() {
                return Cmd::None;
            }
            m.selected = at;
            m.selected_pane = Section::All;
            m.show_selected();
            m.focus_selected()
        }
        // The rail's Files/Settings actions (spec §1): Files opens `$HOME`
        // through the file seam, Settings takes the settings spawn path.
        LauncherMsg::OpenHome => m.open_home(),
        LauncherMsg::OpenFolder(path) => m.open_folder(&path),
        LauncherMsg::OpenSettings => m.open_settings(),
        // Power actions: each calls the `icedtea-session` CLI per
        // [`power_argv`]. A failed call surfaces as `m.status`, never silently;
        // a success dismisses the menu, as the session is going away.
        LauncherMsg::Power(action) => handle_power(m, action),
        LauncherMsg::PowerAnswered(action, answer) => {
            let asked = m.asked.iter().position(|asked| *asked == action);
            if let Some(asked) = asked {
                m.asked.remove(asked);
            }
            match answer {
                // Unless another menu has asked, and this one was opened for something else. The
                // screen that locks closes any of them: see `panel::update`.
                Ok(()) if asked.is_some() && action != PowerAction::Lock => return m.close(),
                Ok(()) => {}
                Err(text) => m.status = Some(text),
            }
            Cmd::None
        }
        LauncherMsg::ConfigCame(loaded) => {
            m.config_came(&loaded);
            m.refocus()
        }
        LauncherMsg::Saving(saving) => {
            m.hear_of_saving(saving);
            Cmd::None
        }
        LauncherMsg::StoreChanged(change) => {
            m.store_changed(&change.0, &change.1);
            m.refocus()
        }
        LauncherMsg::Close => m.close(),
    }
}

/// What to say of `err`, which asking for `action` ended with.
fn power_failure(action: PowerAction, err: &std::io::Error) -> String {
    match err.kind() {
        std::io::ErrorKind::TimedOut => power_timeout_message(action),
        std::io::ErrorKind::WouldBlock => power_silent_message(action),
        std::io::ErrorKind::ResourceBusy => power_earlier_message(action),
        _ => power_error_message(action, &err.to_string()),
    }
}

/// One power action (extracted from [`update`]), through [`power_argv`] and
/// `power_run`, on a thread of its own.
/// Logout needs a confirm press — the first arms, which the flyout's row
/// shows, the second quits. A failure closes the
/// flyout, which would cover the status with the bar at the top.
fn handle_power(m: &mut LauncherModel, action: PowerAction) -> Cmd<LauncherMsg> {
    // A lock does no harm along with any other, or late. It waits for as long as it takes, and
    // must not keep the user from logging out.
    let is_lock = action == PowerAction::Lock;
    if !is_lock && m.power_waits_for().is_some() {
        // That may still be done, and this one with it. The status line says so.
        m.status = None;
        return m.close_menu();
    }
    if action == PowerAction::Logout && !m.logout_armed.replace(true) {
        return Cmd::None;
    }
    m.logout_armed.set(false);
    let (program, args) = power_argv(action);
    // `power_run` stays as the injection seam for tests.
    let run = m.power_run;
    let power = PowerLine::clone(&m.power);
    let ask = move || {
        let answer = run(program, args).map_err(|err| power_failure(action, &err));
        if let Err(text) = &answer {
            tracing::warn!(%text, "a power action failed");
        }
        let mut power = power.lock().unwrap_or_else(|e| e.into_inner());
        if !is_lock {
            power.waits_for = None;
        }
        // The menu may be gone by now.
        if let Some(answers) = &power.answers {
            let _ = answers.send(LauncherMsg::PowerAnswered(action, answer));
        }
    };
    let thread = std::thread::Builder::new().name("launcher-power".into());
    m.hear_of_power();
    // Held until it is noted, as the answer may come at once.
    let mut power = m.power.lock().unwrap_or_else(|e| e.into_inner());
    match thread.spawn(ask) {
        Ok(_) => {
            if !is_lock {
                power.waits_for = Some(action);
            }
            m.asked.push(action);
            m.status = None;
        }
        Err(err) => m.status = Some(power_error_message(action, &err.to_string())),
    }
    drop(power);
    m.close_menu()
}

/// One line of the keyboard's map: a list row, or a row of tiles.
#[derive(Debug, PartialEq, Eq)]
struct Line {
    pane: Section,
    /// Whether the line is of a tile grid, and not a list's.
    grid: bool,
    /// Each cell's first column, and the result it shows.
    cells: Vec<(u32, usize)>,
}

/// `members` as the lines [`pack_tiles`] makes of them.
fn grid_lines(pane: Section, size: u32, members: &[usize]) -> Vec<Line> {
    let span = tile_span(size);
    members
        .chunks(tiles_per_row(span))
        .map(|row| Line {
            pane,
            grid: true,
            cells: (0u32..)
                .map(|i| i * span)
                .zip(row.iter().copied())
                .collect(),
        })
        .collect()
}

/// Where the selection is in `lines`: its line, and its place on it. The pane
/// may have lost it to a new query; then its first place anywhere.
fn place(m: &LauncherModel, lines: &[Line]) -> Option<(usize, usize)> {
    let selected = m.selected?;
    let find = |pane: Option<Section>| {
        lines.iter().enumerate().find_map(|(at, line)| {
            let cell = line.cells.iter().position(|&(_, i)| i == selected)?;
            (pane.is_none() || pane == Some(line.pane)).then_some((at, cell))
        })
    };
    find(Some(m.selected_pane)).or_else(|| find(None))
}

/// Where the arrow keys go on from: the selection, or the [top hit](LauncherModel::top_hit),
/// which is marked already.
fn place_marked(m: &LauncherModel, lines: &[Line]) -> Option<(usize, usize)> {
    place(m, lines).or_else(|| {
        m.top_hit(&m.results())?;
        let first = lines.iter().position(|line| line.pane == Section::All)?;
        Some((first, 0))
    })
}

/// Select the cell at `(line, cell)` of `lines`, or nothing.
fn select(m: &mut LauncherModel, lines: &[Line], at: Option<(usize, usize)>) -> Cmd<LauncherMsg> {
    let found = at.and_then(|(line, cell)| {
        let line = lines.get(line)?;
        Some((line.pane, line.cells.get(cell)?.1))
    });
    if let Some((pane, _)) = found {
        m.selected_pane = pane;
    }
    m.selected = found.map(|(_, index)| index);
    m.show_selected();
    // What is being typed goes on in the search box.
    match m.search_focused && !m.query.is_empty() {
        true => Cmd::None,
        false => m.focus_selected(),
    }
}

/// Left/Right (extracted from [`update`]). Among tiles they go one tile back
/// or on, from line to line and, at the ends of a pane, into the next one. In
/// a list, where there is nothing beside a row, they go to the start of the
/// pane before or after it. The selection stays a result index (what launch
/// addresses) plus the pane it is in, whose row of the app is the one marked.
fn move_across(m: &mut LauncherModel, right: bool) -> Cmd<LauncherMsg> {
    let lines = m.lines(&m.results());
    let Some((line, cell)) = place_marked(m, &lines) else {
        return select(m, &lines, Some((0, 0)));
    };
    let here = &lines[line];
    let to = if here.grid {
        if right && cell + 1 < here.cells.len() {
            Some((line, cell + 1))
        } else if right {
            (line + 1 < lines.len()).then_some((line + 1, 0))
        } else if cell > 0 {
            Some((line, cell - 1))
        } else {
            line.checked_sub(1)
                .map(|above| (above, lines[above].cells.len() - 1))
        }
    } else if right {
        lines
            .iter()
            .skip(line)
            .position(|other| other.pane != here.pane)
            .map(|on| (line + on, 0))
    } else {
        lines[..line]
            .iter()
            .rfind(|other| other.pane != here.pane)
            .and_then(|before| lines.iter().position(|other| other.pane == before.pane))
            .map(|start| (start, 0))
    };
    // Past either end the selection stays where it is.
    select(m, &lines, to.or(Some((line, cell))))
}

/// Up/Down (extracted from [`update`]). They go a line up or down in all that
/// is shown, whatever pane that is in, and there to the cell nearest in
/// column, the last one where that line is shorter. With nothing marked they
/// start at the first line or the last.
fn move_vertical(m: &mut LauncherModel, up: bool) -> Cmd<LauncherMsg> {
    let lines = m.lines(&m.results());
    let Some((line, cell)) = place_marked(m, &lines) else {
        let last = lines
            .last()
            .map(|line| (lines.len() - 1, line.cells.len() - 1));
        return select(m, &lines, if up { last } else { Some((0, 0)) });
    };
    let next = if up {
        line.checked_sub(1)
    } else {
        Some(line + 1)
    };
    let to = next
        .and_then(|next| Some((next, lines.get(next)?)))
        .map(|(next, other)| {
            let column = lines[line].cells[cell].0;
            let cell = other.cells.iter().rposition(|&(at, _)| at <= column);
            (next, cell.unwrap_or(0))
        });
    select(m, &lines, to.or(Some((line, cell))))
}

/// The open context menu's body, as a popup view. Reads only the menu
/// target, so its caller can snapshot it for the popup closure.
///
/// `on_click` takes a `Msg` *value* (`ui/src/view/builders.rs:999`), not a
/// closure, so each item builds the message it fires with the id cloned in.
///
/// Production reaches the body through the owned snapshot the popup payload
/// needs (`menu_body`); this model-based entry point is the tests' window
/// onto the same builder.
#[cfg(test)]
fn context_menu_view(m: &LauncherModel) -> View<LauncherMsg> {
    menu_body(menu_snapshot(m).as_ref())
}

/// The owned snapshot a menu popup's closure rebuilds its body from: the
/// model cannot be borrowed inside the payload (`App::run`'s popup closure
/// is a plain `Fn`), so the target and the pin state are resolved once at
/// open time. Same shape as the clipboard popover's cloned rows.
struct MenuSnapshot {
    target: MenuTarget,
    /// Whether the app is pinned to Start; drives the label and the message alike.
    start_pinned: bool,
    /// Whether the app is currently pinned to the taskbar; drives both the
    /// label and which message the row fires.
    bar_pinned: bool,
    /// "Pin to taskbar" / "Unpin from taskbar"; `None` for a tile, and for an
    /// app the compositor would not launch from there.
    bar_label: Option<&'static str>,
    /// The model's own: whether the next press on Log out does it.
    logout_armed: Rc<Cell<bool>>,
}

/// Lift a click point in a row's border-box-local space into window-frame
/// space: local + the row's window origin.
///
/// `on_pointer_up_with_button` reports node-local coordinates
/// (`ui/src/view/app.rs`: `point - alloc.border_box.origin`), while
/// `Positioner::anchor_rect` is documented and used as window space
/// (`ui/src/window/popup.rs`, `ui/src/window/mod.rs`'s `open_popup`). The
/// two must be composed, or a right-click near the window's bottom anchors
/// the menu near its top.
fn menu_anchor_point(row: Rect, local: (f64, f64)) -> (f64, f64) {
    (f64::from(row.x) + local.0, f64::from(row.y) + local.1)
}

/// Decide what the frame hook publishes for a pending menu: `None` when the
/// gate is closed (no menu requested or open) or nothing is pending, else the
/// one clicked node's window-frame border box — an empty map when the node
/// has not been laid out, in which case `MenuAnchorReady` logs and anchors to
/// the local point.
///
/// Pure over the gate + the toolkit's border-box lookup so the "no menu, no
/// work" rule is testable without a `Window`, and on-demand (one node, one
/// lookup) rather than a full per-row scan every frame.
fn pending_menu_boxes(
    open: bool,
    pending: Option<&str>,
    border_box: impl Fn(&str) -> Option<Rect>,
) -> Option<HashMap<String, Rect>> {
    if !open {
        return None;
    }
    let node = pending?;
    Some(
        border_box(node)
            .map(|bbox| HashMap::from([(node.to_string(), bbox)]))
            .unwrap_or_default(),
    )
}

/// The `App::on_frame` hook: when a context menu is pending, publish the
/// clicked node's window-frame border box and ask `update` to open the popup
/// (`MenuAnchorReady`). The gate cell is the panel's `open_popover_cell`
/// pattern — the hook cannot see the model — so with no menu pending or open
/// it does no work at all.
///
/// On demand, not every frame: the whole point is to avoid the O(rows x tree)
/// scan a per-frame republish would cost on the All-apps list.
///
/// Any other size, or scale, of the surface than the last is a [`LauncherMsg::SurfaceChanged`].
pub fn menu_frame_hook(
    menu_open: Rc<Cell<bool>>,
    pending: MenuPending,
    boxes: Rc<RefCell<HashMap<String, Rect>>>,
    tx: InboxSender<LauncherMsg>,
) -> impl FnMut(&Window) {
    let mut last_surface = None;
    move |w: &Window| {
        if crate::panel::is_another(&mut last_surface, (w.size(), w.exact_scale())) {
            let _ = tx.send(LauncherMsg::SurfaceChanged);
        }
        let node = pending.borrow().as_ref().map(|(node, _)| node.clone());
        let published = pending_menu_boxes(menu_open.get(), node.as_deref(), |id| {
            w.allocation(id).map(|alloc| alloc.border_box)
        });
        let Some(published) = published else {
            return;
        };
        *boxes.borrow_mut() = published;
        let _ = tx.send(LauncherMsg::MenuAnchorReady);
    }
}

fn menu_snapshot(m: &LauncherModel) -> Option<MenuSnapshot> {
    let target = &m.menu()?.target;
    let logout_armed = Rc::clone(&m.logout_armed);
    match target {
        MenuTarget::App { id } => {
            let bar_pinned = m.taskbar_pins().is_pinned(id);
            Some(MenuSnapshot {
                target: target.clone(),
                start_pinned: m.pins.is_pinned(id),
                bar_pinned,
                bar_label: if bar_pinned {
                    Some("Unpin from taskbar")
                } else {
                    let launchable = m.index.find(id).is_none_or(DesktopEntry::launchable);
                    launchable.then_some("Pin to taskbar")
                },
                logout_armed,
            })
        }
        MenuTarget::Tile { .. } => Some(MenuSnapshot {
            target: target.clone(),
            start_pinned: false,
            bar_pinned: false,
            bar_label: None,
            logout_armed,
        }),
        MenuTarget::Power => Some(MenuSnapshot {
            target: target.clone(),
            start_pinned: false,
            bar_pinned: false,
            bar_label: None,
            logout_armed,
        }),
    }
}

/// Build the menu column from a snapshot (or the empty container when no
/// menu is open). Separate from [`context_menu_view`] so the popup payload
/// can call it on its owned copy.
///
/// The `#launcher_menu` root carries [`menu_root_key`]: an open popup holds
/// the seat's keyboard grab (`ui/src/window/mod.rs`'s `open_popup` →
/// `popup.grab`), so the seat's keys route to the popup tree
/// (`ui/src/view/app.rs`'s `route` swaps that tree in for the surface the
/// event arrived on), where the launcher root's `on_key` cannot see them.
/// Escape must be the popup's own to dismiss.
fn menu_body(snapshot: Option<&MenuSnapshot>) -> View<LauncherMsg> {
    let Some(snapshot) = snapshot else {
        return box_(Orientation::Vertical, Vec::new())
            .id("launcher_menu")
            .on_key(menu_root_key);
    };
    let mut rows: Vec<View<LauncherMsg>> = Vec::new();
    match &snapshot.target {
        MenuTarget::App { id } => {
            rows.push(menu_item(None, "Open").id("menu_open").on_click(
                LauncherMsg::ActivateResult {
                    kind: ProviderKind::App,
                    id: id.clone(),
                },
            ));
            let pin_label = match snapshot.start_pinned {
                true => "Unpin from Start",
                false => "Pin to Start",
            };
            rows.push(
                menu_item(None, pin_label)
                    .id("menu_pin_start")
                    .on_click(LauncherMsg::SetPinned(id.clone(), !snapshot.start_pinned)),
            );
            let bar_msg = if snapshot.bar_pinned {
                LauncherMsg::UnpinFromTaskbar(id.clone())
            } else {
                LauncherMsg::PinToTaskbar(id.clone())
            };
            if let Some(bar_label) = snapshot.bar_label {
                rows.push(
                    menu_item(None, bar_label)
                        .id("menu_pin_taskbar")
                        .on_click(bar_msg),
                );
            }
            rows.push(
                menu_item(None, "Open file location")
                    .id("menu_file_location")
                    .on_click(LauncherMsg::OpenFileLocation(id.clone())),
            );
        }
        MenuTarget::Tile { id } => {
            rows.push(
                menu_item(None, "Unpin from Start")
                    .id("menu_unpin")
                    .on_click(LauncherMsg::UnpinFromStart(id.clone())),
            );
        }
        MenuTarget::Power => rows.extend(power_rows(snapshot.logout_armed.get())),
    }
    box_(Orientation::Vertical, rows)
        .id("launcher_menu")
        .halign(Align::Fill)
        .on_key(menu_root_key)
}

/// The popup's key map: Escape dismisses the menu. The root key map
/// ([`root_key`]) only sees keys while the launcher's own tree has the
/// keyboard; once the popup grabs the seat, its tree is the one routed to,
/// so the dismiss binding has to live here too.
fn menu_root_key(ev: &KeyEvent) -> Option<LauncherMsg> {
    matches!(ev.keysym, xkb::Keysym::Escape).then_some(LauncherMsg::ContextMenuDismissed)
}

/// The whole menu: a transparent `#launcher_surface` whose padding is the
/// shadow's room ([`SHADOW_INSET`]), holding the `#launcher` panel. Every
/// launcher rule in `style.css` is scoped under those two ids.
///
/// The panel is the rail beside one column: the search field, then the
/// mode-dispatched content. The status line renders only while some failure
/// owns one. The top hit carries `.suggested-action` (existing toolkit
/// vocabulary — no new theme machinery); the keyboard selection carries
/// `active`, the same class the bar uses for the same "this is the one"
/// meaning.
pub fn view(m: &LauncherModel) -> View<LauncherMsg> {
    let menu_open = m.menu.is_some();
    let text_key: fn(&str) -> Option<LauncherMsg> = match m.mode() {
        _ if m.search_focused || menu_open => |_| None,
        Mode::AllApps => letter_jump,
        Mode::Pinned | Mode::Results => typed,
    };
    let selected = m.selected.is_some();
    let panel = box_(Orientation::Horizontal, [left_rail(m), column(m)])
        .id("launcher")
        // The panel is its whole surface, less the shadow's room.
        .halign(Align::Fill)
        .vexpand(true)
        // The panel holds every control, so it sees every key first.
        .on_focus_in(LauncherMsg::FocusMoved)
        .on_key(move |ev: &KeyEvent| root_key(ev, menu_open, selected, text_key));
    let surface = box_(Orientation::Vertical, [panel])
        .id("launcher_surface")
        .halign(Align::Fill)
        .vexpand(true);
    if m.bar_top {
        surface.class("bar-top")
    } else {
        surface
    }
}

/// Where Tab goes on from while the search box has the focus and the arrow keys go through what
/// is found: from the selected row.
#[must_use]
pub fn tab_from(m: &LauncherModel) -> Option<String> {
    let is_apart = m.search_focused && m.selected.is_some();
    is_apart.then(|| selected_node_id(m, &m.results()))?
}

/// The column beside the rail: search, then content, then any status.
fn column(m: &LauncherModel) -> View<LauncherMsg> {
    let mut column = vec![search_box(m), content(m).halign(Align::Fill).vexpand(true)];
    if let Some(status) = m.status_line() {
        // Beside the power flyout, which is over the start of the column.
        let is_power = |menu: &ContextMenu| menu.target == MenuTarget::Power;
        let left = if m.menu.as_ref().is_some_and(is_power) {
            MENU_WIDTH as i32
        } else {
            0
        };
        column.push(
            label(&status)
                .wrap(true)
                .margin(0, 0, 0, left)
                .id("launcher_status"),
        );
    }
    box_(Orientation::Vertical, column)
        .id("launcher_column")
        .spacing(16)
        .hexpand(true)
        .valign(Align::Fill)
}

/// The user's avatar: their initial on a disc (spec §3). It opens Settings,
/// where the account lives; its tooltip names the user.
fn user_chip() -> View<LauncherMsg> {
    let user = std::env::var("USER").unwrap_or_else(|_| "user".to_string());
    let initial = user
        .chars()
        .next()
        .map(|c| c.to_ascii_uppercase())
        .unwrap_or('U');
    button_from(
        badge(&initial.to_string())
            .id("launcher_user_initial")
            .class("user-initial"),
    )
    .id("launcher_user")
    .class("rail")
    .tooltip(&user)
    .accessible_name(&user)
    .halign(Align::Fill)
    .on_click(LauncherMsg::OpenSettings)
}

/// The search field: `edit-find-symbolic` leading the IME-capable search
/// box (M6.1 Spec 2, the same `SearchEntry` the clipboard popover uses):
/// per-keystroke `on_change` filtering — IME commits land as buffer writes
/// — plus the debounced `on_search`, both folding
/// [`LauncherMsg::SearchChanged`]; Enter launches the top hit. The field
/// carries `.focused` while the box has the focus, for its accent
/// underline.
fn search_box(m: &LauncherModel) -> View<LauncherMsg> {
    let field = box_(
        Orientation::Horizontal,
        [
            image_named("edit-find-symbolic")
                .pixel_size(16)
                .id("launcher_search_icon"),
            search_entry(&m.query)
                .id(AUTOFOCUS_ID)
                .placeholder("Search applications")
                .hexpand(true)
                .valign(Align::Center)
                .on_change(|text: &str| LauncherMsg::SearchChanged(text.to_owned()))
                .on_search(|text: &str| LauncherMsg::SearchChanged(text.to_owned()))
                .on_activate(LauncherMsg::SearchActivated)
                .on_focus_in(LauncherMsg::SearchFocused(true))
                .on_focus_out(LauncherMsg::SearchFocused(false)),
        ],
    )
    .id("launcher_top")
    .spacing(10)
    .halign(Align::Fill);
    if m.search_focused {
        field.class("focused")
    } else {
        field
    }
}

/// The mode-selected middle content.
fn content(m: &LauncherModel) -> View<LauncherMsg> {
    match m.mode() {
        Mode::AllApps => all_apps(m),
        // `Results` uses the same ranked list the old `All` pane rendered.
        Mode::Pinned | Mode::Results => {
            let results = m.results();
            let top = m.top_hit(&results).map(|result| result.id.clone());
            pinned_content(m, &results, top.as_deref())
        }
    }
}

/// The pinned view: a header (`Pinned` + the `All apps ›` toggle), then the
/// pinned apps and the tile groups as tile grids (`#launcher_content`), then
/// the empty-query sections (only when the query is empty and recency
/// exists), then the All list under a title of its own. With nothing pinned the apps are the tiles
/// ([`all_tiles`]) and what the header names, and there is no list. In `Results` the same shape holds the
/// matches.
fn pinned_content(
    m: &LauncherModel,
    results: &[SearchResult],
    top: Option<&str>,
) -> View<LauncherMsg> {
    let ids: Vec<&str> = results.iter().map(|result| result.id.as_str()).collect();
    // Spec §2: `Results` re-houses the ranked list, so the header names it
    // rather than claiming "Pinned" over search results.
    // With nothing pinned the apps themselves are what there is to pick from,
    // and they take the tiles' place rather than leave a list on its own.
    let tiled = m.mode() == Mode::Pinned && !m.has_tiles(results);
    let title = match (m.mode(), m.waits_for_pins) {
        (Mode::Results, _) => "Results",
        (_, false) if tiled => "Apps",
        (_, false) => "Pinned",
        (_, true) if tiled => "Apps \u{2014} your pins are not loaded yet",
        (_, true) => "Pinned \u{2014} the others are not loaded yet",
    };
    let mut header: Vec<View<LauncherMsg>> = vec![
        label(title)
            .id("launcher_content_title")
            .valign(Align::Center),
        header_spacer(),
    ];
    // Spec §2: the `All apps ›` toggle is offered in `Pinned` only, never in
    // the search `Results` view.
    if m.mode() == Mode::Pinned {
        header.push(
            button("All apps \u{203a}")
                .id("launcher_all_toggle")
                .on_click(LauncherMsg::AllAppsToggled),
        );
    }
    let header = box_(Orientation::Horizontal, header)
        .id("launcher_pinned_header")
        .halign(Align::Fill);
    let mut rows: Vec<View<LauncherMsg>> = vec![
        box_(
            Orientation::Vertical,
            if tiled {
                vec![all_tiles(m, results)]
            } else {
                vec![pinned_tiles(m, results), tiles_pane(m, results, &ids)]
            },
        )
        .id("launcher_content")
        .halign(Align::Fill)
        .spacing(TILE_GAP_PX),
    ];
    let section_title = |title: &str| {
        label(title)
            .id(&format!("launcher_section_{title}"))
            .class("section-title")
            .halign(Align::Start)
    };
    if m.query.trim().is_empty() {
        for section in m.sections() {
            rows.push(section_title(section.title));
            let entries = section.ids.iter().filter_map(|id| m.index.find(id));
            rows.extend(entries.map(|entry| app_row(m, entry, section.section, results, None)));
        }
    }
    if !tiled {
        // In `Results` the header is the title of this list.
        if m.query.trim().is_empty() {
            rows.push(section_title("All apps"));
        }
        let all_rows: Vec<View<LauncherMsg>> = results
            .iter()
            .map(|result| result_row(m, result, results, top))
            .collect();
        if all_rows.is_empty() && m.mode() == Mode::Results {
            rows.push(label("Nothing found").id("launcher_nothing"));
        }
        rows.push(box_(Orientation::Vertical, all_rows).id("launcher_all"));
    }
    // Every app is listed here too (and every match, in `Results`), so this
    // scrolls for the same reason the A–Z list does.
    let list = box_(Orientation::Vertical, rows)
        .id("launcher_pinned_list")
        .spacing(12);
    content_column(header, scrolling(m, list, "launcher_pinned_scroll")).id("launcher_pinned")
}

/// A flexible gap that pushes a row's other children to its edges.
fn header_spacer() -> View<LauncherMsg> {
    box_(Orientation::Horizontal, [] as [View<LauncherMsg>; 0]).hexpand(true)
}

/// A content view: its header, fixed, over the list that scrolls under it.
fn content_column(header: View<LauncherMsg>, list: View<LauncherMsg>) -> View<LauncherMsg> {
    box_(Orientation::Vertical, [header, list])
        .hexpand(true)
        .valign(Align::Fill)
}

/// The node id of the selected row, in the pane the selection is in:
/// one app can have a row in each.
fn selected_node_id(m: &LauncherModel, results: &[SearchResult]) -> Option<String> {
    let result = results.get(m.selected?)?;
    Some(match result.kind {
        ProviderKind::App => format!("{}_{}", m.selected_pane.prefix(), result.id),
        _ => result_node_id(result.kind, &result.id),
    })
}

/// The node id of `id`'s row in the All pane, for every kind of result: apps
/// by [`entry_button`]'s `app_` prefix, the rest as [`result_button`] hashes
/// them.
fn result_node_id(kind: ProviderKind, id: &str) -> String {
    match kind {
        ProviderKind::App => format!("app_{id}"),
        ProviderKind::Settings => format!("settings_{}", stable_key(id)),
        ProviderKind::File => format!("file_{}", stable_key(id)),
    }
}

/// `list` in a viewport filling the rest of its column, scrolled to the row
/// that is [shown](LauncherModel::shown). To one that takes the focus otherwise than by the
/// pointer it scrolls by itself.
///
/// The lists are usually several pages long, so a selection that moved
/// off-screen would look like nothing had happened.
///
/// The views take turns in one scroller, so each names its content: a new
/// view or query starts at the top.
fn scrolling(m: &LauncherModel, list: View<LauncherMsg>, id: &str) -> View<LauncherMsg> {
    let scroller = scrolled_window(list)
        .id(id)
        .hscrollbar_policy(Policy::Never)
        .vscrollbar_policy(Policy::Automatic)
        .scroll_reset(&format!("{:?}:{}", m.mode(), m.query))
        .halign(Align::Fill)
        .vexpand(true);
    match &m.shown {
        Some(node) => scroller.scroll_to(node).scroll_request(m.selections),
        None => scroller,
    }
}

/// The A–Z list: the `‹ Back` control, then one letter header and its app
/// rows per `alphabet()` bucket (letters ascending, `'#'` last).
///
/// The keyboard selection (letter jump, arrows) is highlighted here as in the
/// other panes.
fn all_apps(m: &LauncherModel) -> View<LauncherMsg> {
    let results = m.results();
    let header = box_(
        Orientation::Horizontal,
        [
            button("\u{2039} Back")
                .id("launcher_back")
                .on_click(LauncherMsg::BackToPinned),
            header_spacer(),
        ],
    )
    .id("launcher_allapps_header")
    .halign(Align::Fill);
    let mut rows: Vec<View<LauncherMsg>> = Vec::new();
    rows.extend(m.alphabet().into_iter().flat_map(|(letter, ids)| {
        let mut group = vec![
            label(&letter.to_string())
                .id(&format!("launcher_letter_{letter}"))
                .class("section-title")
                .halign(Align::Start),
        ];
        let entries = ids.iter().filter_map(|id| m.index.find(id));
        group.extend(entries.map(|entry| app_row(m, entry, Section::All, &results, None)));
        group
    }));
    let list = box_(Orientation::Vertical, rows).id("launcher_allapps");
    // Spec §2: "a single scrollable A–Z list". Its letter jump is in
    // [`root_key`], to work wherever the focus is.
    content_column(header, scrolling(m, list, "launcher_allapps_scroll"))
        .id("launcher_allapps_view")
}

/// The left rail (spec §3): a 48 px column of icon buttons at its bottom —
/// the user's avatar, their folders, Files, Settings, then Power — the way
/// Win10's Start keeps them in the panel's lower-left corner.
///
/// The [`rail_spacer`] is what pushes them down: the toolkit's `Box`
/// centres its children as a group (`justify_content: center`,
/// `ui/src/layout.rs`), so without a flexible child the buttons would sit
/// in the rail's vertical centre.
fn left_rail(m: &LauncherModel) -> View<LauncherMsg> {
    let folder = |folder: &Folder| {
        let open = LauncherMsg::OpenFolder(folder.path.clone());
        rail_action(folder.dir.id(), &folder.name, folder.dir.icon(), open)
    };
    let mut actions = vec![user_chip()];
    actions.extend(m.folders.iter().map(folder));
    actions.extend([
        rail_action("files", "Files", "folder-symbolic", LauncherMsg::OpenHome),
        rail_action(
            "settings",
            "Settings",
            "preferences-system-symbolic",
            LauncherMsg::OpenSettings,
        ),
    ]);
    box_(
        Orientation::Vertical,
        [
            rail_spacer(),
            box_(Orientation::Vertical, actions)
                .id("launcher_rail_actions")
                .halign(Align::Fill),
            rail_power(),
        ],
    )
    .id("launcher_rail")
    .width_request(RAIL_PX)
    .valign(Align::Fill)
}

/// A flexible gap that absorbs the rail's free vertical space, pushing the
/// buttons to the rail's bottom (`vexpand` is the plain-child growth prop,
/// `ui/src/widgets/mod.rs`).
fn rail_spacer() -> View<LauncherMsg> {
    box_(Orientation::Vertical, [] as [View<LauncherMsg>; 0])
        .id("launcher_rail_spacer")
        .vexpand(true)
}

/// One rail entry: an icon-only button folding `msg` on click (spec §1:
/// Files opens `$HOME`, Settings opens the settings app). Its tooltip is
/// its name, for the eye and for the accessibility tree alike. The folders come
/// and go, and by its key each button keeps the focus that it has.
fn rail_action(id: &str, name: &str, icon: &str, msg: LauncherMsg) -> View<LauncherMsg> {
    button_from(image_named(icon).pixel_size(RAIL_ICON_PX))
        .id(&format!("launcher_rail_{id}"))
        .key(stable_key(id))
        .class("rail")
        .tooltip(name)
        .halign(Align::Fill)
        .on_click(msg)
}

/// One app as a tile a column wide, in this pane.
fn app_tile(
    m: &LauncherModel,
    section: Section,
    entry: &DesktopEntry,
    results: &[SearchResult],
) -> View<LauncherMsg> {
    let mut tile = entry_button(
        section,
        entry,
        tile_content(section.prefix(), entry, 1),
        MenuTarget::App {
            id: entry.id.clone(),
        },
    )
    .class("launcher-tile")
    .width_request(TILE_PX - TILE_CHROME_PX)
    .height_request(TILE_HEIGHT_PX - TILE_CHROME_PX);
    if m.is_selected(section, ProviderKind::App, &entry.id, results) {
        tile = tile.class("active");
    }
    tile
}

/// Every app as a tile grid, for want of a pinned one. The tiles are still the
/// All pane's to the keyboard and to a menu.
fn all_tiles(m: &LauncherModel, results: &[SearchResult]) -> View<LauncherMsg> {
    let tiles = results
        .iter()
        .filter_map(|result| m.index.find(&result.id))
        .map(|entry| app_tile(m, Section::All, entry, results))
        .collect();
    pack_tiles(
        "launcher_all".to_string(),
        |i| format!("launcher_all_row_{i}"),
        1,
        tiles,
    )
}

/// The pinned apps as a tile grid (spec §3), in result order.
fn pinned_tiles(m: &LauncherModel, results: &[SearchResult]) -> View<LauncherMsg> {
    let tiles: Vec<View<LauncherMsg>> = results
        .iter()
        .filter(|result| result.kind == ProviderKind::App && m.pins.is_pinned(&result.id))
        .filter_map(|result| m.index.find(&result.id))
        .map(|entry| app_tile(m, Section::Pinned, entry, results))
        .collect();
    pack_tiles(
        "launcher_pinned_rows".to_string(),
        |i| format!("launcher_pinned_row_{i}"),
        1,
        tiles,
    )
}

/// The tiles pane: one group container per tile group, holding the member
/// tiles that match the filter. Spec §4's grouped, row-major grid: each
/// tile's width follows its group's `size` in [`TILE_PX`] columns and
/// [`tile_grid`] packs the members into rows of [`TILE_COLUMNS`].
/// A tile can be dragged to another place in its group or in another ([`TilePlace`]).
fn tiles_pane(
    m: &LauncherModel,
    results: &[SearchResult],
    result_ids: &[&str],
) -> View<LauncherMsg> {
    let mark = m.tile_drag.as_ref().and_then(TileDrag::target);
    let groups: Vec<View<LauncherMsg>> = m
        .tiles
        .groups()
        .iter()
        .filter_map(|group| {
            let members: Vec<&DesktopEntry> = group
                .ids
                .iter()
                .filter(|id| result_ids.contains(&id.as_str()))
                .filter_map(|id| m.index.find(id))
                .collect();
            if members.is_empty() {
                return None;
            }
            let shown: Arc<[String]> = members.iter().map(|entry| entry.id.clone()).collect();
            let members = members
                .into_iter()
                .map(|entry| {
                    let is_selected =
                        m.is_selected(Section::Tiled, ProviderKind::App, &entry.id, results);
                    let tile = tile_row(entry, group.size, is_selected);
                    match mark.filter(|(target, _)| *target == entry.id) {
                        Some((_, false)) => tile.class("drop-before"),
                        Some((_, true)) => tile.class("drop-after"),
                        None => tile,
                    }
                })
                .collect();
            let span = tile_span(group.size);
            let header = row_text(&group.name, WIDE_ROW_CHARS);
            Some(
                box_(
                    Orientation::Vertical,
                    [
                        in_full(label(&header), &[&header], &group.name)
                            .id(&format!("tile_group_header_{}", group.name))
                            .class("section-title")
                            .halign(Align::Start),
                        tile_grid(&group.name, group.size, members)
                            .drop_accept("text/plain")
                            .on_drag_motion(move |x, y| {
                                LauncherMsg::TileDraggedTo(TilePlace::at(&shown, span, (x, y)))
                            })
                            .on_drag_leave(LauncherMsg::TileDraggedTo(None))
                            .on_drop(|_| LauncherMsg::TileDropped),
                    ],
                )
                .spacing(6)
                .halign(Align::Fill)
                .id(&format!("tile_group_{}", group.name)),
            )
        })
        .collect();
    box_(Orientation::Vertical, groups)
        .id("launcher_tiles")
        .spacing(12)
        .halign(Align::Fill)
        .valign(Align::Start)
}

/// Pack one group's tiles into a row-major grid: a tile of span `size`
/// occupies `size` of [`TILE_COLUMNS`] columns, and a tile that would
/// overflow the current row starts a new one. `members` is in tile order, so
/// the packing never reorders them. `size` is per group (`TileGroup`), so
/// every member here shares the same span ([`tile_span`]).
fn tile_grid(name: &str, size: u32, members: Vec<View<LauncherMsg>>) -> View<LauncherMsg> {
    pack_tiles(
        format!("tile_grid_{name}"),
        |i| format!("tile_row_{name}_{i}"),
        size,
        members,
    )
}

/// How many of [`TILE_COLUMNS`] columns a tile of a group of `size` takes: at
/// least one and at most all, whatever the config says.
fn tile_span(size: u32) -> u32 {
    size.clamp(1, TILE_COLUMNS)
}

/// How wide a tile of `span` columns is, in px, the gaps between those included.
fn tile_width(span: u32) -> i32 {
    #[allow(
        clippy::cast_possible_wrap,
        reason = "the span is at most TILE_COLUMNS"
    )]
    let span = span as i32;
    span * TILE_PX + (span - 1) * TILE_GAP_PX
}

/// How many tiles `span` columns wide a row has.
fn tiles_per_row(span: u32) -> usize {
    (TILE_COLUMNS / span) as usize
}

/// [`tile_grid`]'s packing under any ids: `grid_id` for the grid and
/// `row_id(i)` for its `i`th row. Rows and tiles are [`TILE_GAP_PX`] apart.
fn pack_tiles(
    grid_id: String,
    row_id: impl Fn(usize) -> String,
    size: u32,
    members: Vec<View<LauncherMsg>>,
) -> View<LauncherMsg> {
    let per_row = tiles_per_row(tile_span(size));
    let mut rows: Vec<Vec<View<LauncherMsg>>> = Vec::new();
    for tile in members {
        match rows.last_mut() {
            Some(row) if row.len() < per_row => row.push(tile),
            _ => rows.push(vec![tile]),
        }
    }
    let rows: Vec<View<LauncherMsg>> = rows
        .into_iter()
        .enumerate()
        .map(|(i, row)| {
            box_(Orientation::Horizontal, row)
                .id(&row_id(i))
                .spacing(TILE_GAP_PX)
                .halign(Align::Start)
        })
        .collect();
    box_(Orientation::Vertical, rows)
        .id(&grid_id)
        .spacing(TILE_GAP_PX)
        .halign(Align::Fill)
}

/// Characters of a name a row with the content column to itself shows.
const WIDE_ROW_CHARS: usize = 48;

/// Characters of a settings or file result's title, and of the subtitle
/// beside it.
pub(crate) const RESULT_TITLE_CHARS: usize = 32;
const RESULT_SUBTITLE_CHARS: usize = 28;

/// Characters of a name each unit of a tile's width shows.
const TILE_UNIT_CHARS: usize = 12;

/// How wide `text` is, in the width of a narrow character: a full-width one is
/// two, a control or combining one nothing.
pub(crate) fn text_cells(text: &str) -> usize {
    text.chars().map(|c| c.width().unwrap_or(0)).sum()
}

/// `text` cut to `max` characters, with an ellipsis where it was longer. A
/// full-width character counts as the two it is as wide as.
///
/// A list is as wide as its widest row, so one unbounded name (a file's, say)
/// would push the tiles, and every other row's centred text, off the panel.
pub(crate) fn row_text(text: &str, max: usize) -> String {
    let text: String = text.chars().filter(|c| !c.is_control()).collect();
    if text_cells(&text) <= max {
        return text;
    }
    let mut used = 1; // the ellipsis
    let mut out: String = text
        .chars()
        .take_while(|&c| {
            used += c.width().unwrap_or(0);
            used <= max
        })
        .collect();
    out.push('\u{2026}');
    out
}

/// `view`, which shows `full` as the texts `shown`, telling what they do not:
/// where they are less, all of it is the tooltip; and there or where they are
/// more than one, of which a screen reader would say the first, it is the
/// accessible name. Whatever shortens a text ([`row_text`], [`tile_lines`])
/// puts it through this.
pub(crate) fn in_full<Msg: Clone + 'static>(
    view: View<Msg>,
    shown: &[&str],
    full: &str,
) -> View<Msg> {
    // A line break stands for a space, or for nothing.
    let solid = |c: &char| !c.is_whitespace();
    let texts = shown.iter().flat_map(|text| text.chars());
    let whole = texts.filter(solid).eq(full.chars().filter(solid));
    if whole && shown.len() == 1 {
        return view;
    }
    let full = clamp_label(full);
    let view = view.accessible_name(&full);
    if whole { view } else { view.tooltip(&full) }
}

/// `name` on at most two lines of `max` cells each, broken at a space where
/// there is one, and cut where that is not enough.
fn tile_lines(name: &str, max: usize) -> Vec<String> {
    let name = clamp_label(name);
    if text_cells(&name) <= max {
        return vec![name];
    }
    let mut used = 0;
    let fits = name
        .char_indices()
        .find(|(_, c)| {
            used += c.width().unwrap_or(0);
            used > max
        })
        .map_or(name.len(), |(at, _)| at);
    // The space after a full first line is not part of either.
    let space = name[..fits].rfind(' ').filter(|at| *at > 0);
    let at = if name[fits..].starts_with(' ') {
        fits
    } else {
        space.unwrap_or(fits)
    };
    let (first, rest) = name.split_at(at);
    vec![
        first.trim_end().to_owned(),
        row_text(rest.trim_start(), max),
    ]
}

/// The icon for one entry at `px`, as [`LauncherModel::open`] resolved it.
///
/// `prefix` is the owning row's id namespace (`app`, `pinned`, `tile`,
/// `section_…`): the same app renders in several panes at once, so the icon
/// node must carry the row's prefix or the empty-query view repeats ids.
pub(crate) fn entry_icon(prefix: &str, entry: &DesktopEntry, px: i32) -> View<LauncherMsg> {
    app_image(entry.image.as_ref(), px).id(&format!("{prefix}_{}_image", entry.id))
}

/// A list row's content: the 24 px icon, then the name. The second value is
/// the name as shown.
fn row_content(prefix: &str, entry: &DesktopEntry) -> (View<LauncherMsg>, Vec<String>) {
    let shown = row_text(&entry.name, WIDE_ROW_CHARS);
    let content = row_box(vec![
        entry_icon(prefix, entry, ROW_ICON_PX),
        label(&shown).valign(Align::Center),
    ]);
    (content, vec![shown])
}

/// A list row's children, 12 px apart from its left edge.
fn row_box(mut children: Vec<View<LauncherMsg>>) -> View<LauncherMsg> {
    // The filler keeps the rest left: a `Box` centres its children.
    children.push(header_spacer());
    box_(Orientation::Horizontal, children)
        .spacing(12)
        .halign(Align::Fill)
        .hexpand(true)
}

/// A tile's content (spec §3): the 32 px icon top-left, the name
/// bottom-left, on two lines if it needs them, `span` columns wide. The second
/// value is the name as shown.
fn tile_content(prefix: &str, entry: &DesktopEntry, span: u32) -> (View<LauncherMsg>, Vec<String>) {
    let chars = (span.max(1) as usize * TILE_UNIT_CHARS).min(WIDE_ROW_CHARS);
    let shown = tile_lines(&entry.name, chars);
    let lines = shown.iter().map(|line| label(line).halign(Align::Start));
    let content = box_(
        Orientation::Vertical,
        [
            entry_icon(prefix, entry, TILE_ICON_PX).halign(Align::Start),
            box_(Orientation::Vertical, [] as [View<LauncherMsg>; 0]).vexpand(true),
            box_(Orientation::Vertical, lines).halign(Align::Start),
        ],
    )
    .halign(Align::Fill)
    .hexpand(true)
    .valign(Align::Fill)
    .vexpand(true);
    (content, shown)
}

/// One entry button: click launches, right-click opens the row/tile context
/// menu at the release point (`target` distinguishes an app row from a
/// tile), any other button is inert. Exactly one handler
/// (`on_pointer_up_with_button`) so a left release can never double-fire
/// through a second `on_click` (M5-D5 §5).
///
/// `content` is the row's or tile's body and `shown` the name as it has it
/// ([`in_full`]). The body is a view child of the button (not the `Label`
/// prop, so the icon can lead), so `ButtonC` sets neither `.text-button` nor `.image-button`: the `.launcher-entry` class is what
/// the launcher sheet styles instead.
fn entry_button(
    section: Section,
    entry: &DesktopEntry,
    (content, shown): (View<LauncherMsg>, Vec<String>),
    target: MenuTarget,
) -> View<LauncherMsg> {
    let id = entry.id.as_str();
    let launch = LauncherMsg::ActivateResult {
        kind: ProviderKind::App,
        id: entry.id.clone(),
    };
    let node = format!("{}_{id}", section.prefix());
    let shown: Vec<&str> = shown.iter().map(String::as_str).collect();
    in_full(button_from(content), &shown, &entry.name)
        .class("launcher-entry")
        // Several panes share one parent and may list the same app.
        .key(stable_key(&format!("{}:{id}", section.prefix())))
        .id(&node)
        .on_focus_in(LauncherMsg::RowFocused(
            section,
            ProviderKind::App,
            entry.id.clone(),
        ))
        .on_activate(launch.clone())
        .on_pointer_up_with_button(move |x, y, pressed| {
            if pressed == BTN_RIGHT {
                LauncherMsg::ContextMenuOpened {
                    target: target.clone(),
                    at: (x, y),
                    node: node.clone(),
                }
            } else if pressed == BTN_LEFT {
                launch.clone()
            } else {
                LauncherMsg::Ignore
            }
        })
}

/// One app row: an [`entry_button`] with the pane's id prefix, plus the
/// top-hit and keyboard-selection classes.
fn app_row(
    m: &LauncherModel,
    entry: &DesktopEntry,
    section: Section,
    results: &[SearchResult],
    top: Option<&str>,
) -> View<LauncherMsg> {
    let mut row = entry_button(
        section,
        entry,
        row_content(section.prefix(), entry),
        MenuTarget::App {
            id: entry.id.clone(),
        },
    );
    if top == Some(entry.id.as_str()) {
        row = row.class("suggested-action");
    }
    if m.is_selected(section, ProviderKind::App, &entry.id, results) {
        row = row.class("active");
    }
    row
}

/// Render one result in the All pane: an app result uses its row button; a
/// settings or file result uses a plain activation button.
fn result_row(
    m: &LauncherModel,
    result: &SearchResult,
    results: &[SearchResult],
    top: Option<&str>,
) -> View<LauncherMsg> {
    let selected = m.is_selected(Section::All, result.kind, &result.id, results);
    match result.kind {
        ProviderKind::App => match m.index.find(&result.id) {
            Some(entry) => app_row(m, entry, Section::All, results, top),
            None => label(&result.title),
        },
        ProviderKind::Settings => {
            let icon = "preferences-system-symbolic";
            result_button("settings", icon, result, selected, top)
        }
        ProviderKind::File => {
            let folder = m.folder(&result.id).map(|folder| folder.dir.icon());
            let icon = folder.unwrap_or("text-x-generic-symbolic");
            result_button("file", icon, result, selected, top)
        }
    }
}

/// One non-app result row: a button that activates its result, dressed as an
/// app row (24 px icon, then the title) with its subtitle — a file's
/// directory — after it in secondary text. The node id is hashed (a file id
/// is a path) and prefixed per provider so the `app_`/`pinned_` probes never
/// collide with it.
fn result_button(
    prefix: &str,
    icon: &str,
    result: &SearchResult,
    selected: bool,
    top: Option<&str>,
) -> View<LauncherMsg> {
    let title = row_text(&result.title, RESULT_TITLE_CHARS);
    let mut content = vec![
        image_named(icon).pixel_size(ROW_ICON_PX),
        label(&title).valign(Align::Center),
    ];
    let (mut shown, mut full) = (vec![title], result.title.clone());
    if let Some(subtitle) = &result.subtitle {
        let cut = row_text(subtitle, RESULT_SUBTITLE_CHARS);
        content.push(label(&cut).class("secondary").valign(Align::Center));
        shown.extend([",".to_owned(), cut]);
        full = format!("{full}, {subtitle}");
    }
    let shown: Vec<&str> = shown.iter().map(String::as_str).collect();
    let mut row = in_full(button_from(row_box(content)), &shown, &full)
        .class("launcher-entry")
        .key(stable_key(&format!("{prefix}:{}", result.id)))
        .id(&result_node_id(result.kind, &result.id))
        .on_focus_in(LauncherMsg::RowFocused(
            Section::All,
            result.kind,
            result.id.clone(),
        ))
        .on_click(LauncherMsg::ActivateResult {
            kind: result.kind,
            id: result.id.clone(),
        });
    if top == Some(result.id.as_str()) {
        row = row.class("suggested-action");
    }
    if selected {
        row = row.class("active");
    }
    row
}

/// One tile: an [`entry_button`] carrying the group-size width, the app id
/// as its drag payload, and the
/// keyboard-selection class, which its All twin has not then.
///
/// Left-click launches and right-click opens the tile's context menu through
/// the same handlers an app row uses (with a `Tile` target); a drag's
/// completing release is a drop/cancel, never a `PointerUp`, so a reorder
/// never also launches.
fn tile_row(entry: &DesktopEntry, size: u32, selected: bool) -> View<LauncherMsg> {
    let span = tile_span(size);
    let mut row = entry_button(
        Section::Tiled,
        entry,
        tile_content("tile", entry, span),
        MenuTarget::Tile {
            id: entry.id.clone(),
        },
    )
    .class("launcher-tile")
    .width_request(tile_width(span) - TILE_CHROME_PX)
    .height_request(TILE_HEIGHT_PX - TILE_CHROME_PX)
    .drag_source(&entry.id)
    .on_drag_start(LauncherMsg::TileDragStarted(entry.id.clone()))
    .on_drag_end(|_| LauncherMsg::TileDragEnded);
    if selected {
        row = row.class("active");
    }
    row
}

/// The rail's Power button: it opens the power flyout ([`power_rows`]) the
/// way a right-click opens a row's menu, anchored at the button's top-right
/// corner.
fn rail_power() -> View<LauncherMsg> {
    button_from(image_named("system-shutdown-symbolic").pixel_size(RAIL_ICON_PX))
        .id("launcher_power")
        .class("rail")
        .tooltip("Power")
        .halign(Align::Fill)
        .on_click(LauncherMsg::ContextMenuOpened {
            target: MenuTarget::Power,
            at: (f64::from(RAIL_PX), 0.0),
            node: "launcher_power".to_string(),
        })
}

/// One item of a popup menu, across the menu's width: its icon, if it has one,
/// then its name, from the left.
fn menu_item(icon: Option<&str>, name: &str) -> View<LauncherMsg> {
    let mut content: Vec<View<LauncherMsg>> = Vec::new();
    if let Some(icon) = icon {
        content.push(image_named(icon).pixel_size(16));
    }
    content.push(label(name).valign(Align::Center));
    button_from(row_box(content)).halign(Align::Fill)
}

/// The power flyout's rows: lock / log out / suspend / restart / shut down,
/// each an icon and a name. View-only: each folds `LauncherMsg::Power`,
/// which [`update`] routes through [`power_argv`] (the `icedtea-session`
/// CLI via `power_run`), logout with a confirm press, which its own row asks
/// for once `logout_armed`; every failure
/// surfaces as `status`, never silently.
fn power_rows(logout_armed: bool) -> Vec<View<LauncherMsg>> {
    [
        (
            "power_lock",
            "system-lock-screen-symbolic",
            PowerAction::Lock,
        ),
        (
            "power_logout",
            "system-log-out-symbolic",
            PowerAction::Logout,
        ),
        (
            "power_suspend",
            "weather-clear-night-symbolic",
            PowerAction::Suspend,
        ),
        (
            "power_reboot",
            "system-reboot-symbolic",
            PowerAction::Reboot,
        ),
        (
            "power_off",
            "system-shutdown-symbolic",
            PowerAction::PowerOff,
        ),
    ]
    .into_iter()
    .map(|(id, icon, action)| {
        let confirm = logout_armed && action == PowerAction::Logout;
        let name = match confirm {
            true => "Confirm log out",
            false => power_name(action),
        };
        let row = menu_item(Some(icon), name)
            .id(id)
            .on_click(LauncherMsg::Power(action));
        if confirm { row.class("confirm") } else { row }
    })
    .collect()
}

/// The root key map: typing filters, arrows move within and across panes,
/// Enter launches, Escape dismisses an open context menu (else closes the
/// launcher).
///
/// `on_key` sits on the root, which sees every key before the focused widget
/// does: what this map declines goes on to it, text to the `SearchEntry` above
/// all.
///
/// Precondition: some node must hold the keyboard focus — with an empty
/// focus ring `App` drops keys before any view sees them. `run_surface` opts
/// in to [`App::with_autofocus_id`](icedtea_ui::view::App), which focuses
/// the search box on open.
///
/// `menu_open` is captured at view time: an open context menu owns Escape
/// (dismiss it), so the close-the-launcher fold only sees the key when no
/// menu is up. So is `selected`: with nothing selected Enter is declined, and
/// the toolkit presses the focused button with it.
///
/// `text_key` is what text does here: a [`letter_jump`] in the A–Z list, a
/// search ([`typed`]) elsewhere. It declines everything while the search box
/// has the focus, since this map sees every key first.
fn root_key(
    ev: &KeyEvent,
    menu_open: bool,
    selected: bool,
    text_key: fn(&str) -> Option<LauncherMsg>,
) -> Option<LauncherMsg> {
    match ev.keysym {
        xkb::Keysym::Escape if menu_open => Some(LauncherMsg::ContextMenuDismissed),
        xkb::Keysym::Escape => Some(LauncherMsg::Close),
        xkb::Keysym::Return | xkb::Keysym::KP_Enter | xkb::Keysym::ISO_Enter => {
            selected.then_some(LauncherMsg::ActivateSelected)
        }
        xkb::Keysym::Up | xkb::Keysym::KP_Up => Some(LauncherMsg::MoveUp),
        xkb::Keysym::Down | xkb::Keysym::KP_Down => Some(LauncherMsg::MoveDown),
        xkb::Keysym::Left | xkb::Keysym::KP_Left => Some(LauncherMsg::MoveLeft),
        xkb::Keysym::Right | xkb::Keysym::KP_Right => Some(LauncherMsg::MoveRight),
        _ if !ev.mods.intersects(Mods::CTRL | Mods::ALT | Mods::LOGO) => {
            ev.utf8.as_deref().and_then(text_key)
        }
        _ => None,
    }
}

/// Text typed outside the search box starts a search. Not Space: it presses
/// the focused button.
fn typed(text: &str) -> Option<LauncherMsg> {
    let searches =
        !text.is_empty() && !text.contains(|c: char| c.is_whitespace() || c.is_control());
    searches.then(|| LauncherMsg::Typed(text.to_string()))
}

/// Spec §2: a single letter jumps to its place in the A–Z list. Enter, Escape
/// and Space carry text too, and are not letters.
fn letter_jump(text: &str) -> Option<LauncherMsg> {
    let mut chars = text.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_alphanumeric() => Some(LauncherMsg::LetterJump(c)),
        _ => None,
    }
}

impl LauncherModel {
    /// Give the selected row the keyboard focus.
    fn focus_selected(&self) -> Cmd<LauncherMsg> {
        selected_node_id(self, &self.results()).map_or(Cmd::None, Cmd::FocusId)
    }

    /// True when the `(kind, id)` row in `section` is the selected one of
    /// `results`. The kind is part of the match because the merged result
    /// list mixes apps, settings pages and files, and Up/Down select across
    /// all three: a settings or file row must light when the keyboard lands
    /// on it, exactly as Enter activates it.
    fn is_selected(
        &self,
        section: Section,
        kind: ProviderKind,
        id: &str,
        results: &[SearchResult],
    ) -> bool {
        let selected = self.selected.and_then(|i| results.get(i));
        let is_it = selected.is_some_and(|result| result.kind == kind && result.id == id);
        is_it && self.selected_pane == section
    }
}

/// A stable reconciler key for one app id: the rows reorder on every
/// keystroke, so positional identity would smear hover and focus across
/// rows as the list filters.
fn stable_key(id: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    id.hash(&mut hasher);
    hasher.finish()
}

/// A live menu: how to ask it to dismiss itself, the thread running
/// it, and its completion signal.
struct LiveMenu {
    stop: icedtea_ui::view::InboxSender<LauncherMsg>,
    handle: std::thread::JoinHandle<()>,
    done: crossbeam_channel::Receiver<()>,
}

impl LiveMenu {
    /// Whether it dismissed itself, or died: what it would complete with is gone then.
    fn has_ended(&self) -> bool {
        use crossbeam_channel::TryRecvError;

        self.handle.is_finished() || !matches!(self.done.try_recv(), Err(TryRecvError::Empty))
    }
}

/// Reap a menu that has ended: it joins after thread teardown only
/// (microseconds — the child completes past `App::run`). One that died
/// without completing frees the slot all the same, or Start would brick
/// forever on one dead menu; a panicked child logs its payload as an error.
fn reap(menu: LiveMenu) {
    let ended = menu.handle.join();
    icedtea_ui::icons::heap::closed();
    if let Err(payload) = ended {
        // The payload is `Box<dyn Any>`: report a string one, note any
        // other, and free the slot either way.
        if let Some(msg) = payload.downcast_ref::<String>() {
            tracing::error!(%msg, "the launcher surface thread panicked; its slot is free");
        } else if let Some(msg) = payload.downcast_ref::<&str>() {
            tracing::error!(%msg, "the launcher surface thread panicked; its slot is free");
        } else {
            tracing::error!(
                "the launcher surface thread panicked with a non-string payload; its slot is free"
            );
        }
    }
}

/// The launcher supervisor (B1 Task 5): the second surface's whole
/// lifecycle on its own thread, beside the panel's loop.
///
/// The panel's `Msg::StartClicked` arm sends the new `launcher_open` bit
/// down `rx`; this thread opens one surface per [`LauncherCtl::Open`] (a child
/// thread running [`run_surface`]) and dismisses it per
/// [`LauncherCtl::Close`]. The child's own
/// close paths (Escape, successful launch) report back through the panel
/// inbox as `panel::Msg::LauncherClosed`, which clears the bit — so a
/// `Close` that arrives with no live menu is simply late news, never an
/// error. Dropping the sender (panel teardown) ends this thread.
///
/// Every failure here degrades to "the menu never opens", never a panic
/// and never the panel: this runs on a foreign thread, so no
/// `unwrap`/`expect` anywhere below — errors log and notify the panel shut.
pub fn supervise(
    rx: crossbeam_channel::Receiver<LauncherCtl>,
    panel_tx: icedtea_ui::view::InboxSender<crate::panel::Msg>,
    bar_position: String,
    icons: IconWorker,
    stage: Arc<LauncherStage>,
) {
    // The bar's pinned prefix tracks the launcher live, not just at login.
    let pins_tx = panel_tx.clone();
    let tell_bar = move |pins: &[String]| {
        let pins = crate::launcher::resolve_taskbar_pins(pins, &crate::launcher::default_dirs());
        // A dropped receiver means the panel is gone; ignore it, as `notify` does.
        let _ = pins_tx.send(crate::panel::Msg::TaskbarPinsChanged(pins));
    };
    let shared = Shared {
        icons,
        store: MenuStore::new(icedtea_registry_schema::connect_in_time, tell_bar),
        power: PowerLine::default(),
        folders: FolderReader::new(Places::from_env()),
        opener: Opener::default(),
        stage,
    };
    // A reopen that arrives while the old menu is still tearing down (an
    // `Open` during shutdown) cannot spawn yet — the slot is held — so the
    // intent waits in `pending_open` until the end of that menu frees the
    // slot, then spawns. A `Close` clears it: an explicit close cancels the
    // reopen.
    let mut running: Option<LiveMenu> = None;
    let mut pending_open = None;
    let no_menu = crossbeam_channel::never();

    loop {
        let ended = running.as_ref().map_or(&no_menu, |menu| &menu.done);
        select! {
            recv(rx) -> ctl => {
                let Ok(ctl) = ctl else {
                    break;
                };
                if let Some(menu) = running.take_if(|menu| menu.has_ended()) {
                    reap(menu);
                }
                let LauncherCtl::Open(number) = ctl else {
                    pending_open = None;
                    if let Some(menu) = &running {
                        // Ask the live menu to dismiss itself through its
                        // own close path: it notifies the panel and quits
                        // its loop. A failed send means it already left;
                        // its end is next.
                        let _ = menu.stop.send(LauncherMsg::Close);
                    }
                    continue;
                };
                if running.is_some() {
                    pending_open = Some(number);
                    continue;
                }
                // This spawn consumes a fresh `Open` or a waiting reopen.
                pending_open = None;
                spawn_menu(number, &panel_tx, &bar_position, &shared, &mut running);
            }
            // Its completion, or the end of its thread without one.
            recv(ended) -> _ => {
                if let Some(menu) = running.take() {
                    reap(menu);
                }
                if let Some(number) = pending_open.take() {
                    spawn_menu(number, &panel_tx, &bar_position, &shared, &mut running);
                }
            }
        }
    }
    // The panel dropped its end (process teardown): ask a live menu to
    // dismiss itself and end. No join — the process is going away, and
    // joining a loop that may never fold again would hang teardown.
    if let Some(menu) = running.take() {
        let _ = menu.stop.send(LauncherMsg::Close);
    }
}

/// What the menus have in common, one after the other.
#[derive(Clone)]
struct Shared {
    icons: IconWorker,
    store: MenuStore,
    power: PowerLine,
    folders: FolderReader,
    opener: Opener,
    /// What the bar goes by as well.
    stage: Arc<LauncherStage>,
}

/// Spawn one launcher surface into `running`: the `supervise` loop's spawn
/// step, shared by fresh `Open`s and waiting reopens. Every failure here
/// degrades to "the menu never opens", never a panic and never the panel:
///
/// this runs on a foreign thread, so no `unwrap`/`expect` below — errors
/// log and notify the panel shut.
fn spawn_menu(
    number: u64,
    panel_tx: &icedtea_ui::view::InboxSender<crate::panel::Msg>,
    bar_position: &str,
    shared: &Shared,
    running: &mut Option<LiveMenu>,
) {
    let (inbox, stop) = match icedtea_ui::view::Inbox::<LauncherMsg>::new() {
        Ok(pair) => pair,
        Err(err) => {
            tracing::warn!(%err, "the launcher inbox failed; Start does nothing");
            let _ = panel_tx.send(crate::panel::Msg::LauncherClosed(number));
            return;
        }
    };
    let position = bar_position.to_string();
    let shared = shared.clone();
    let closed = panel_tx.clone();
    let (done_tx, done_rx) = crossbeam_channel::bounded(1);
    match std::thread::Builder::new()
        .name("launcher-surface".into())
        .spawn(move || run_surface(number, &position, &shared, closed, inbox, done_tx))
    {
        Ok(handle) => {
            *running = Some(LiveMenu {
                stop,
                handle,
                done: done_rx,
            });
        }
        Err(err) => {
            tracing::warn!(%err, "the launcher thread failed to spawn");
            let _ = panel_tx.send(crate::panel::Msg::LauncherClosed(number));
        }
    }
}

/// Map the toolkit's popup lifecycle onto the launcher's messages. The
/// launcher's only popup is the context menu, so both events are its:
/// `Opened` records the key an action or Escape closes, `Dismissed` drops
/// the model's copy after the compositor already tore the surface down.
///
/// `pub` so the offscreen integration gate can wire the same production
/// mapping `run_surface` installs.
#[must_use]
pub fn menu_popup_message(ev: PopupEvent) -> Option<LauncherMsg> {
    match ev {
        PopupEvent::Opened(key) => Some(LauncherMsg::MenuPopupOpened(key)),
        PopupEvent::Dismissed(key) => Some(LauncherMsg::MenuPopupDismissed(key)),
        PopupEvent::OpenFailed => Some(LauncherMsg::MenuPopupFailed),
        // `PopupEvent` is `#[non_exhaustive]`; an event this launcher does
        // not know stays unmapped.
        _ => None,
    }
}

/// The model of the menu that is about to open. All menus of the shell have the same `power`,
/// and what comes of it is sent to `answers`.
fn model_of_menu(
    wm: Rc<dyn CompositorCommands>,
    bar_position: &str,
    power: &PowerLine,
    answers: InboxSender<LauncherMsg>,
) -> LauncherModel {
    let mut model = LauncherModel::new(wm);
    model.bar_top = bar_position == "top";
    model.answers = Some(answers);
    model.power = PowerLine::clone(power);
    model
}

/// What [`LauncherModel::on_persist`] does: it gives `store` what is new since the last time.
fn write_back(
    store: MenuStore,
    opened: Rc<RefCell<Option<icedtea_registry_schema::LauncherConfig>>>,
) -> Rc<dyn Fn(icedtea_registry_schema::LauncherConfig)> {
    Rc::new(move |launcher| {
        let before = opened
            .borrow_mut()
            .as_mut()
            .map(|opened| std::mem::replace(opened, launcher.clone()));
        match before {
            Some(before) => store.save(&before, &launcher),
            None => store.join(&launcher),
        }
    })
}

/// One launcher surface, start to dismissal (blocking, on its own thread).
///
/// Builds the model with its own D-Bus proxy (a blocking connection per
/// thread is the established `CompositorProxy` pattern), seeds the stores
/// from the persisted config, opens the [`spec()`] surface and runs the
/// `App` until a close path quits it. Every exit notifies the panel shut —
/// the notification is idempotent, so the error exits and the post-`run`
/// one can safely overlap.
fn run_surface(
    number: u64,
    bar_position: &str,
    shared: &Shared,
    panel_tx: icedtea_ui::view::InboxSender<crate::panel::Msg>,
    inbox: icedtea_ui::view::Inbox<LauncherMsg>,
    done: crossbeam_channel::Sender<()>,
) {
    use crate::compositor_client::CompositorProxy;
    use crate::panel::Offline;

    let Shared {
        icons,
        store,
        power,
        folders,
        opener,
        stage,
    } = shared;
    let notify = {
        let panel_tx = panel_tx.clone();
        Rc::new(move || {
            let _ = panel_tx.send(crate::panel::Msg::LauncherClosed(number));
        })
    };
    let wm: Rc<dyn CompositorCommands> = match CompositorProxy::new() {
        Ok(proxy) => Rc::new(proxy),
        Err(err) => {
            tracing::error!(%err, "no session bus; launcher launch commands disabled");
            Rc::new(Offline)
        }
    };
    let mut model = model_of_menu(wm, bar_position, power, inbox.sender());
    // The launcher's pins/tiles/recency live in the registry. If they are not here yet the menu
    // opens without them, and has them once they come. Until then what is done is only added to
    // them: the defaults over a config that only failed to load would erase it.
    match store.load(inbox.sender()) {
        Some(loaded) => model.config_came(&loaded),
        None => {
            tracing::warn!("the menu opens without its pins; they have yet to be read");
            model.waits_for_pins = true;
        }
    }
    let icons_tx = inbox.sender();
    model.icons = Some(icons.client(move |found| {
        let _ = icons_tx.send(LauncherMsg::IconsResolved(found));
    }));
    // Not waited for: they may be on a disk that hangs. The files to search come the same way.
    (model.folders, model.files) = folders.open(inbox.sender());
    model.file_open = xdg_open(opener.clone());
    model.on_close = Some(notify.clone());
    // Write-back for the next open: pins reach the launcher keys as they are made,
    // and what was launched on every close, on the thread of the store: the menu goes at once.
    model.on_persist = Some(write_back(store.clone(), Rc::clone(&model.opened)));
    model.open();
    store.look_again();
    let window = match icedtea_ui::window::Window::open(
        spec(bar_position),
        crate::style::sheet_in(&crate::style::look(), crate::style::For::Panel),
        icedtea_ui::text::FontDatabase::new(),
    ) {
        Ok(mut window) => {
            let stage = Arc::clone(stage);
            window.show_if(move || stage.enter(number));
            // Only the panel takes input, and the shadow's room around it is
            // see-through: the root's `.launcher-surface` drops the theme's
            // window background (`style.css`).
            window.set_input_region(Some(&[input_region(bar_position)]));
            window.root().add_class("launcher-surface");
            window
        }
        Err(err) => {
            crate::note_end("opening the launcher", &err.into());
            let _ = done.send(());
            notify();
            return;
        }
    };
    // The open menu's own probe lines, beside `$ICEDTEA_PROBE_REPORT` (the
    // panel's own pattern in `main.rs`). Only a harness sets the env var,
    // so this is inert in a real session.
    let probe_report = std::env::var_os("ICEDTEA_PROBE_REPORT").map(|value| {
        let mut path = PathBuf::from(value);
        path.set_extension("launchers");
        path
    });
    // And those of its context menu, as the panel has them of its popups.
    let menu_report = probe_report.as_ref().map(|it| it.with_extension("menus"));
    // The last start menu may have closed with one.
    if let Some(path) = &menu_report
        && let Err(err) = icedtea_ui::report::replace(path, "")
    {
        tracing::warn!(?path, %err, "the report of the last context menu stays");
    }
    let last_menu = Rc::new(Cell::new(None));
    let opened_menu = Rc::clone(&last_menu);
    let mut last_lines = Vec::new();
    // The frame hook needs the boxes, gate and inbox sender after the model
    // and inbox move into the App.
    let menu_boxes = Rc::clone(&model.menu_boxes);
    let menu_open = Rc::clone(&model.menu_open);
    let menu_pending = Rc::clone(&model.menu_pending);
    let frame_tx = inbox.sender();
    let look_tx = inbox.sender();
    opener.menu_opened(inbox.sender());
    let _listening = crate::style::on_change(move || drop(look_tx.send(LauncherMsg::LookChanged)));
    let mut on_frame = menu_frame_hook(menu_open, menu_pending, menu_boxes, frame_tx);
    let commits = window.commits();
    let mut is_shown = false;
    let mut app = icedtea_ui::view::App::new(model, update, view)
        .with_sheet_from(crate::style::following(crate::style::For::Panel))
        .with_inbox(inbox)
        .with_autofocus_id(AUTOFOCUS_ID)
        .with_tab_from(tab_from)
        .with_popups_dismissed_by_press(true)
        // The menu popup's lifecycle: `Opened` records the key Escape and a
        // menu action close, `Dismissed` folds the outside-click that already
        // tore the surface down. Without this hook the launcher never hears
        // either, and the popup would outlive its model.
        .on_popup(move |event| {
            if let PopupEvent::Opened(key) = event {
                opened_menu.set(Some(key));
            }
            menu_popup_message(event)
        })
        // Publish the clicked row/tile's window-frame border box on demand,
        // gated so no work runs while no menu is pending or open. A
        // right-click cannot resolve its own window-frame anchor (the
        // handler's point is node-local); this hook does, then asks `update`
        // to open the popup.
        .on_frame(move |window| {
            let has_come = || commits.load(std::sync::atomic::Ordering::Relaxed) > 0;
            if !is_shown && has_come() {
                is_shown = true;
                let _ = panel_tx.send(crate::panel::Msg::LauncherShown(number));
            }
            on_frame(window);
            if let Some(path) = &menu_report {
                let lines = last_menu
                    .get()
                    .map(|key| crate::panel::popup_report_lines(window, key));
                crate::panel::write_popup_report(path, &lines.unwrap_or_default(), &mut last_lines);
            }
        });
    if let Some(path) = probe_report {
        app = app.with_probe_report(path);
    }
    if let Err(err) = app.run(window) {
        crate::note_end("the launcher", &err);
    }
    // Before the next one opens.
    opener.menu_closed();
    store.look_again();
    // Completion first: the supervisor may open the next menu off this,
    // and it must never see a stale slot. Then the panel notification.
    let _ = done.send(());
    notify();
}

#[cfg(test)]
mod focus_model;

#[cfg(test)]
mod tests {
    use icedtea_ui::icons::desktop::AppIcons;
    use icedtea_ui::view::{Kind, PropName};

    use super::*;
    use crate::launcher::user_dirs::UserDir;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    /// A recording [`CompositorCommands`]: `RefCell`, not `Mutex` — the unit
    /// tests and `update` are single-threaded. The cross-thread mock the
    /// harness needs lives in `shell/tests/support/mod.rs`.
    ///
    /// One of four `MockWm`s (the others: `shell/tests/support/mod.rs`,
    /// `shell/tests/launcher.rs`, `shell/src/panel.rs`'s unit tests —
    /// threading genuinely differs, so no structural unification). Each
    /// must implement every [`CompositorCommands`] method: `focus_window`,
    /// `close_window`, `set_workspace`, `spawn_app`, `open_settings`.
    struct MockWm {
        spawns: RefCell<Vec<String>>,
        succeed: Cell<bool>,
    }

    impl MockWm {
        fn ok() -> Self {
            Self {
                spawns: RefCell::new(Vec::new()),
                succeed: Cell::new(true),
            }
        }

        fn failing() -> Self {
            Self {
                spawns: RefCell::new(Vec::new()),
                succeed: Cell::new(false),
            }
        }
    }

    impl CompositorCommands for MockWm {
        fn focus_window(&self, _id: u32) {}
        fn minimize_window(&self, _id: u32) {}
        fn close_window(&self, _id: u32) {}
        fn set_workspace(&self, _id: u32) {}
        fn spawn_app(&self, app_id: &str) -> bool {
            self.spawns.borrow_mut().push(app_id.to_string());
            self.succeed.get()
        }
        fn open_settings(&self, page: &str) -> bool {
            self.spawn_app(&format!("settings:{page}"))
        }
    }

    fn no_icons() -> IconWorker {
        IconWorker::new(|| {
            AppIcons::new(
                Vec::new(),
                icedtea_ui::icons::IconTheme::with_name_and_roots("none", Vec::new()),
            )
        })
    }

    /// A power runner that always succeeds, standing in for the real
    /// `icedtea-session` CLI (which no test may execute).
    fn ok_power(_program: &str, _args: &[&str]) -> std::io::Result<()> {
        Ok(())
    }

    /// A power runner that always fails, standing in for a denied or
    /// missing `icedtea-session`.
    fn denied_power(_program: &str, _args: &[&str]) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "permission denied",
        ))
    }

    fn entry(id: &str, name: &str) -> DesktopEntry {
        DesktopEntry {
            id: id.into(),
            name: name.into(),
            generic_name: None,
            exec: id.into(),
            icon: None,
            categories: Vec::new(),
            keywords: Vec::new(),
            nodisplay: false,
            hidden: false,
            only_show_in: Vec::new(),
            not_show_in: Vec::new(),
            wm_class: None,
            terminal: false,
            try_exec: None,
            application: true,
            mime_types: Vec::new(),
            autostart: None,
            image: None,
        }
    }

    /// Four apps, one pinned (`firefox`), one tiled (`firefox` in `Web`,
    /// size 2): the pinned/tiled/plain section split the Left/Right tests
    /// pin.
    fn seeded() -> (LauncherModel, Rc<MockWm>) {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm.clone());
        // Never the real one.
        m.power_run = ok_power;
        m.index = DesktopIndex::from_entries(vec![
            entry("firefox", "Firefox"),
            entry("firetools", "Fire Tools"),
            entry("music", "Music"),
            entry("files", "Files"),
        ]);
        m.pins.pin("firefox");
        m.tiles.ingest("Web", &["firefox".to_string()], 2);
        (m, wm)
    }

    /// The menu, and one that is open on it.
    // Mutation check: start transitions of no length, and leave out `Animations::sheet_changed` for
    // the window, or for the popups.
    #[test]
    fn the_menu_changes_mode_in_one_frame() {
        use crate::style::{For, following, looks};
        use icedtea_ui::view::app::ScriptStep;
        let _alone = crate::style::tests::alone();
        let (mut m, _) = seeded();
        let node = "launcher_power".to_string();
        let boxes = [(node.clone(), Rect::new(0.0, 200.0, 40.0, 40.0))];
        m.menu_boxes.borrow_mut().extend(boxes);
        // Its caret would blink.
        let _ = update(&mut m, LauncherMsg::SearchFocused(false));
        let app = icedtea_ui::view::App::new(
            m,
            |m: &mut LauncherModel, msg| {
                if matches!(msg, LauncherMsg::LookChanged) {
                    looks::to_light();
                }
                update(m, msg)
            },
            view,
        )
        .with_sheet_from(following(For::Panel));
        let menu = LauncherMsg::ContextMenuOpened {
            target: MenuTarget::Power,
            at: (20.0, 0.0),
            node,
        };
        let begin = [menu, LauncherMsg::MenuAnchorReady].map(ScriptStep::Message);
        looks::assert_one_frame(app, (380, 640), begin.into(), LauncherMsg::LookChanged);
    }

    /// Mutation check: give `#launcher .secondary` the colour `@control_border`.
    #[test]
    fn the_menu_can_be_read_in_both_modes() {
        use crate::style::{For, looks::assert_legible};
        let shows = |m: &LauncherModel| {
            assert_legible(For::Panel, Some("launcher-surface"), || view(m));
        };
        let (mut m, _) = seeded();
        let all = UserDir::ALL.map(|dir| folder(dir, std::path::Path::new("/home/me/Music")));
        m.folders = all.into();
        shows(&m);
        let _ = update(&mut m, LauncherMsg::AllAppsToggled);
        shows(&m);
        let _ = update(&mut m, LauncherMsg::SearchChanged("fire".into()));
        let _ = update(&mut m, LauncherMsg::MoveDown);
        m.status = Some("It did not start".into());
        shows(&m);
        // One with something after its name.
        let _ = update(&mut m, LauncherMsg::SearchChanged("displays".into()));
        shows(&m);
        let target = MenuTarget::App {
            id: "firefox".into(),
        };
        for target in [target, MenuTarget::Power] {
            m.menu = Some(ContextMenu {
                target,
                anchor: (0.0, 0.0),
            });
            m.logout_armed.set(true);
            assert_legible(For::Panel, None, || context_menu_view(&m));
        }
    }

    /// Run a `Cmd`'s side effects the way the loop does: `Cmd::Task` bodies,
    /// in order, after the fold. Anything else is inert here.
    fn run_tasks(cmd: Cmd<LauncherMsg>) {
        match cmd {
            Cmd::Task(f) => f(),
            Cmd::Batch(list) => {
                for c in list {
                    run_tasks(c);
                }
            }
            _ => {}
        }
    }

    /// True when the command leaves the loop (`Quit`, alone or batched with
    /// the close notification).
    fn quits(cmd: &Cmd<LauncherMsg>) -> bool {
        match cmd {
            Cmd::Quit => true,
            Cmd::Batch(list) => list.iter().any(|c| matches!(c, Cmd::Quit)),
            _ => false,
        }
    }

    use icedtea_ui::icons::desktop::{AppIcon, GENERIC_APP_ICON};

    /// The theme icon name an `image` view shows.
    fn icon_name(v: &View<LauncherMsg>) -> Option<String> {
        use icedtea_ui::css::value::image::IconRef;
        use icedtea_ui::view::Prop;
        match v.props.get(PropName::Icon) {
            Some(Prop::Icon(IconRef::Theme { name })) => Some(name.to_string()),
            _ => None,
        }
    }

    /// Find the first descendant of `v` whose `id` prop is `id`.
    fn by_id<'a>(v: &'a View<LauncherMsg>, id: &str) -> Option<&'a View<LauncherMsg>> {
        if v.props.str(PropName::Id) == Some(id) {
            return Some(v);
        }
        v.children.iter().find_map(|c| by_id(c, id))
    }

    /// Collect every node id in `v`, in tree order.
    fn collect_ids<'a>(v: &'a View<LauncherMsg>, out: &mut Vec<&'a str>) {
        if let Some(id) = v.props.str(PropName::Id) {
            out.push(id);
        }
        for child in &v.children {
            collect_ids(child, out);
        }
    }

    /// The `classes` of the node `id` names, as owned strings.
    fn classes(v: &View<LauncherMsg>, id: &str) -> Vec<String> {
        match by_id(v, id).expect("node").props.get(PropName::Classes) {
            Some(icedtea_ui::view::Prop::Classes(list)) => {
                list.iter().map(|c| c.to_string()).collect()
            }
            _ => Vec::new(),
        }
    }

    /// The ids of the app rows under the `launcher_all` container.
    fn all_rows(v: &View<LauncherMsg>) -> Vec<String> {
        by_id(v, "launcher_all")
            .expect("all-apps list")
            .children
            .iter()
            .filter_map(|c| c.props.str(PropName::Id))
            .map(str::to_string)
            .collect()
    }

    /// Walk a view tree and collect every node id carrying `id`.
    fn has_id(view: &View<LauncherMsg>, want: &str) -> bool {
        fn walk(v: &View<LauncherMsg>, want: &str) -> bool {
            let here = v
                .props
                .get(icedtea_ui::view::PropName::Id)
                .and_then(|prop| match prop {
                    icedtea_ui::view::Prop::Str(s) => Some(&**s),
                    _ => None,
                })
                .is_some_and(|id| id == want);
            here || v.children.iter().any(|child| walk(child, want))
        }
        walk(view, want)
    }

    #[test]
    fn the_panel_is_the_win10_size() {
        assert_eq!(LAUNCHER_SIZE, (640, 600));
    }

    /// Spec §3: the surface is the panel plus the shadow's room, and only
    /// the panel takes input. The room is above a panel over a bottom bar
    /// and below one under a top bar.
    // Mutation check: return the whole surface (or ignore the bar's side)
    // and an assertion below fails.
    #[test]
    fn the_shadow_inset_is_outside_the_input_region() {
        let inset = SHADOW_INSET as f32;
        let (w, h) = (SURFACE_SIZE.0 as f32, SURFACE_SIZE.1 as f32);
        assert_eq!(spec("bottom").size, SURFACE_SIZE);
        for (position, panel_y) in [("bottom", inset), ("top", 0.0)] {
            let Rect {
                x,
                y,
                width,
                height,
            } = input_region(position);
            assert_eq!((x, y), (0.0, panel_y), "{position}: the panel's corner");
            assert_eq!(
                (width, height),
                (LAUNCHER_SIZE.0 as f32, LAUNCHER_SIZE.1 as f32),
                "{position}: the panel's size"
            );
            assert!(x + width <= w - inset, "{position}: the right inset is out");
            assert!(y + height <= h, "{position}: inside the surface");
            assert_eq!(
                h - height,
                inset,
                "{position}: one inset's height is not input"
            );
        }
    }

    /// Spec §3: pinned apps are tiles in a four-column grid, each with its
    /// 32 px app icon; list rows carry 24 px icons.
    // Mutation check: pack the pinned tiles into rows of 2 (or size their
    // icons at the row size) and an assertion fails.
    #[test]
    fn pinned_apps_are_tiles_in_a_four_column_grid_with_32_px_icons() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        let mut entries = Vec::new();
        for n in 0..6 {
            let mut app = entry(&format!("app{n}"), &format!("App {n}"));
            app.image = Some(AppIcon::Named("utilities-terminal".to_string()));
            entries.push(app);
        }
        m.index = DesktopIndex::from_entries(entries);
        for n in 0..6 {
            m.pins.pin(&format!("app{n}"));
        }
        let v = view(&m);
        let grid = by_id(&v, "launcher_pinned_rows").expect("the pinned grid");
        let per_row: Vec<usize> = grid.children.iter().map(|row| row.children.len()).collect();
        assert_eq!(per_row, [4, 2], "four columns, then the rest");
        let tile = by_id(&v, "pinned_app0").expect("a pinned tile");
        assert!(classes(&v, "pinned_app0").contains(&"launcher-tile".to_string()));
        assert_eq!(
            tile.props.int(PropName::WidthRequest, 0),
            i64::from(TILE_PX - TILE_CHROME_PX)
        );
        assert_eq!(
            tile.props.int(PropName::HeightRequest, 0),
            i64::from(TILE_HEIGHT_PX - TILE_CHROME_PX)
        );
        let icon = by_id(&v, "pinned_app0_image").expect("the tile's icon");
        assert_eq!(icon_name(icon), Some("utilities-terminal".to_string()));
        assert_eq!(
            icon.props.int(PropName::IconSize, 0),
            i64::from(TILE_ICON_PX)
        );
        let row_icon = by_id(&v, "app_app0_image").expect("the list row's icon");
        assert_eq!(
            row_icon.props.int(PropName::IconSize, 0),
            i64::from(ROW_ICON_PX)
        );
    }

    #[test]
    fn the_view_is_three_regions_with_a_rail_and_power_at_its_bottom() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        m.index = DesktopIndex::from_entries(vec![entry("a", "Alpha")]);
        let v = view(&m);
        for id in [
            "launcher_surface",
            "launcher",
            "launcher_top",
            "launcher_column",
            "launcher_rail",
            "launcher_content",
        ] {
            assert!(has_id(&v, id), "the view must carry #{id}");
        }
        assert!(has_id(&v, "launcher_power"), "power lives in the rail");
        let rail = by_id(&v, "launcher_rail").expect("#launcher_rail");
        assert!(
            by_id(rail, "launcher_user").is_some(),
            "the avatar is in the rail"
        );
        // `has_id` walks the whole tree, so it would pass with Power as a
        // sibling of the rail. Scope to the rail: Power must be a descendant
        // of `#launcher_rail` and come *after* `#launcher_rail_actions` in
        // the rail's children order (the rail is a column; that order is
        // what pins Power under the actions).
        assert!(
            by_id(rail, "launcher_power").is_some(),
            "power must be a descendant of #launcher_rail, not a sibling"
        );
        let order: Vec<Option<&str>> = rail
            .children
            .iter()
            .map(|child| child.props.str(PropName::Id))
            .collect();
        let actions = order
            .iter()
            .position(|id| *id == Some("launcher_rail_actions"))
            .expect("#launcher_rail_actions is a rail child");
        let power = order
            .iter()
            .position(|id| *id == Some("launcher_power"))
            .expect("#launcher_power is a rail child");
        assert!(
            power > actions,
            "power must appear after the rail actions: {order:?}"
        );
    }

    #[test]
    fn launcher_spec_anchors_bottom_left_by_default() {
        for position in ["bottom", "anything-else"] {
            let spec = spec(position);
            let Role::Layer(layer) = spec.role else {
                panic!("the launcher is a layer surface");
            };
            assert!(
                layer.anchor.contains(zwlr_layer_surface_v1::Anchor::Left),
                "{position}: anchored left"
            );
            assert!(
                layer.anchor.contains(zwlr_layer_surface_v1::Anchor::Bottom),
                "{position}: anchored bottom"
            );
            assert!(
                !layer.anchor.contains(zwlr_layer_surface_v1::Anchor::Top),
                "{position}: not top"
            );
            assert!(
                !layer.anchor.contains(zwlr_layer_surface_v1::Anchor::Right),
                "{position}: a menu spans no output edge"
            );
        }
    }

    #[test]
    fn launcher_spec_anchors_top_left_for_top() {
        let spec = spec("top");
        let Role::Layer(layer) = spec.role else {
            panic!("the launcher is a layer surface");
        };
        assert!(layer.anchor.contains(zwlr_layer_surface_v1::Anchor::Left));
        assert!(layer.anchor.contains(zwlr_layer_surface_v1::Anchor::Top));
        assert!(!layer.anchor.contains(zwlr_layer_surface_v1::Anchor::Bottom));
    }

    #[test]
    fn launcher_spec_takes_exclusive_keyboard_focus_without_an_exclusive_zone() {
        // `Exclusive` is verified against `wayland-protocols-wlr`'s own
        // `wlr-layer-shell-unstable-v1.xml` (`keyboard_interactivity/exclusive`
        // value 1): the launcher needs keyboard focus, where the panel
        // (`panel::spec`) takes `None`. Zero exclusive zone: the menu
        // overlays (`Layer::Top`), never pushing windows around (spec
        // §Architecture).
        let spec = spec("bottom");
        let Role::Layer(layer) = spec.role else {
            panic!("the launcher is a layer surface");
        };
        assert_eq!(
            layer.layer,
            zwlr_layer_shell_v1::Layer::Top,
            "a menu above the shell surface layer"
        );
        assert_eq!(
            layer.keyboard,
            zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive
        );
        assert_eq!(layer.exclusive_zone, 0);
        assert_eq!(spec.size, SURFACE_SIZE);
    }

    #[test]
    fn a_fresh_launcher_renders_search_pinned_all_tiles_and_power() {
        let (m, _) = seeded();
        let v = view(&m);
        assert_eq!(v.props.str(PropName::Id), Some("launcher_surface"));
        for id in [
            "launcher",
            "launcher_search",
            "launcher_pinned",
            "launcher_all",
            "launcher_tiles",
            "launcher_power",
        ] {
            assert!(by_id(&v, id).is_some(), "#{id} renders at rest");
        }
        assert!(
            by_id(&v, "launcher_status").is_none(),
            "no status line until something reports one"
        );
    }

    #[test]
    fn typing_filters_all_lists_and_marks_the_top_hit_suggested() {
        let (mut m, _) = seeded();
        let _ = update(&mut m, LauncherMsg::SearchChanged("fire".into()));
        let v = view(&m);
        let rows = all_rows(&v);
        // Both names prefix-match "fire" (200 each); the tiebreak is
        // case-insensitive name order ("fire tools" < "firefox"), per the
        // Task-1 matcher contract — the test pins the order, not a guess.
        assert_eq!(rows, vec!["app_firetools", "app_firefox"]);
        assert!(
            classes(&v, "app_firetools").contains(&"suggested-action".to_string()),
            "the top hit carries .suggested-action"
        );
        assert!(
            !classes(&v, "app_firefox").contains(&"suggested-action".to_string()),
            "only the top hit does"
        );
    }

    #[test]
    fn arrow_down_then_up_moves_the_active_selection() {
        let (mut m, _) = seeded();
        assert_eq!(m.selected, None);
        // Pinned, a tile and in the list.
        for _ in 0..3 {
            let _ = update(&mut m, LauncherMsg::MoveDown);
            assert_eq!(m.selected, Some(0));
        }
        let _ = update(&mut m, LauncherMsg::MoveDown);
        assert_eq!(m.selected, Some(1));
        let v = view(&m);
        assert!(classes(&v, "app_firetools").contains(&"active".to_string()));
        let _ = update(&mut m, LauncherMsg::MoveUp);
        assert_eq!(m.selected, Some(0));
    }

    /// Down goes on from the top hit, which Enter opens without it, and one row at a time is
    /// marked.
    // Mutation checks: have it select the top hit; leave that marked beside the selected one.
    #[test]
    fn the_first_down_after_a_search_goes_to_the_second_result() {
        let marked = |m: &LauncherModel| {
            let (v, ids) = (view(m), ["app_firetools", "app_firefox"]);
            let is_marked = |id: &&str| {
                by_id(&v, id).is_some()
                    && classes(&v, id)
                        .iter()
                        .any(|class| ["active", "suggested-action"].contains(&&**class))
            };
            ids.into_iter().filter(is_marked).collect::<Vec<_>>()
        };
        let (mut m, _) = seeded();
        let _ = update(&mut m, LauncherMsg::SearchChanged("fire".into()));
        assert_eq!(marked(&m), ["app_firetools"]);
        let _ = update(&mut m, LauncherMsg::MoveDown);
        assert_eq!(marked(&m), ["app_firefox"]);
        let _ = update(&mut m, LauncherMsg::MoveUp);
        assert_eq!(marked(&m), ["app_firetools"]);
        let _ = update(&mut m, LauncherMsg::SearchChanged("firefox".into()));
        let _ = update(&mut m, LauncherMsg::MoveDown);
        assert_eq!(marked(&m), ["app_firefox"], "the only one");
    }

    // Mutation check: leave the line out, or show it always.
    #[test]
    fn a_search_without_a_match_says_so() {
        let (mut m, _) = seeded();
        for (query, is_nothing) in [("", false), ("fire", false), ("zzzz", true)] {
            let _ = update(&mut m, LauncherMsg::SearchChanged(query.into()));
            assert_eq!(
                by_id(&view(&m), "launcher_nothing").is_some(),
                is_nothing,
                "{query}"
            );
        }
    }

    #[test]
    fn arrow_selecting_a_non_app_result_marks_it_active() {
        // Settings: "displays" is a Settings result (no file provider needed).
        let (mut m, _) = seeded();
        let _ = update(&mut m, LauncherMsg::SearchChanged("displays".into()));
        let results = m.results();
        let idx = results
            .iter()
            .position(|r| r.kind == ProviderKind::Settings && r.id == "displays")
            .expect("displays is a settings result");
        m.selected = Some(idx);
        let settings_id = format!("settings_{}", stable_key("displays"));
        assert!(
            classes(&view(&m), &settings_id).contains(&"active".to_string()),
            "the keyboard-selected settings row must carry .active"
        );

        // Files: the same highlight path through `result_button`.
        let dir =
            std::env::temp_dir().join(format!("icedtea-launcher-active-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        std::fs::write(dir.join("report.txt"), b"x").expect("fixture");
        let (mut m, _) = seeded();
        m.files = Some(FilesProvider::scan(std::slice::from_ref(&dir), 10).into());
        let _ = update(&mut m, LauncherMsg::SearchChanged("report".into()));
        let results = m.results();
        let idx = results
            .iter()
            .position(|r| r.kind == ProviderKind::File)
            .expect("report.txt is a file result");
        m.selected = Some(idx);
        let file_id = format!("file_{}", stable_key(&results[idx].id));
        assert!(
            classes(&view(&m), &file_id).contains(&"active".to_string()),
            "the keyboard-selected file row must carry .active"
        );
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn selection_clamps_at_both_ends() {
        let (mut m, _) = seeded();
        let _ = update(&mut m, LauncherMsg::MoveUp);
        assert_eq!(m.selected, Some(3), "Up from nothing takes the last row");
        let _ = update(&mut m, LauncherMsg::MoveDown);
        assert_eq!(m.selected, Some(3), "Down past the end clamps");
        let _ = update(&mut m, LauncherMsg::SearchChanged("zzzz".into()));
        let _ = update(&mut m, LauncherMsg::MoveDown);
        assert_eq!(m.selected, None, "no rows, no selection");
    }

    #[test]
    fn left_and_right_jump_across_panes() {
        // Visual order mirrors the column: the pinned tiles, then the tile
        // groups, then every All-apps row. firefox is pinned AND tiled, so
        // it owns a row in each pane: the visual rows are
        // [(Pinned,0), (Tiled,0), (All,0..3)] with section starts {0, 1, 2}.
        let (mut m, _) = seeded();
        for _ in 0..4 {
            let _ = update(&mut m, LauncherMsg::MoveDown);
        }
        assert_eq!(m.selected, Some(1));
        let _ = update(&mut m, LauncherMsg::MoveLeft);
        assert_eq!(m.selected, Some(0), "Left steps back to the tile groups");
        assert!(
            classes(&view(&m), "tile_firefox").contains(&"active".to_string()),
            "the tile lights with the selection, not just its All-apps twin"
        );
        let _ = update(&mut m, LauncherMsg::MoveLeft);
        assert_eq!(
            m.selected,
            Some(0),
            "Left again reaches the pinned section's app"
        );
        let _ = update(&mut m, LauncherMsg::MoveLeft);
        assert_eq!(m.selected, Some(0), "past the first pane it stays");
        let _ = update(&mut m, LauncherMsg::MoveRight);
        let _ = update(&mut m, LauncherMsg::MoveRight);
        assert_eq!(
            m.selected,
            Some(0),
            "Right twice reaches the All pane on its first row"
        );
        let _ = update(&mut m, LauncherMsg::MoveDown);
        assert_eq!(m.selected, Some(1), "and Down moves within it");
        // No rows, no selection — in either direction.
        let _ = update(&mut m, LauncherMsg::SearchChanged("zzzz".into()));
        let _ = update(&mut m, LauncherMsg::MoveLeft);
        assert_eq!(m.selected, None);
        let _ = update(&mut m, LauncherMsg::MoveRight);
        assert_eq!(m.selected, None);
    }

    #[test]
    fn enter_with_no_selection_launches_the_top_hit_records_recency_and_quits() {
        let (mut m, wm) = seeded();
        m.open = true;
        let closed = Rc::new(Cell::new(false));
        let flag = closed.clone();
        m.on_close = Some(Rc::new(move || flag.set(true)));
        let _ = update(&mut m, LauncherMsg::SearchChanged("firefox".into()));
        assert!(
            classes(&view(&m), "app_firefox").contains(&"suggested-action".to_string()),
            "the row Enter launches is marked"
        );
        let cmd = update(&mut m, LauncherMsg::ActivateSelected);
        assert_eq!(wm.spawns.borrow().as_slice(), ["firefox".to_string()]);
        assert_eq!(m.recency.count("firefox"), 1);
        assert!(!m.open, "a successful launch dismisses the launcher");
        assert!(quits(&cmd), "dismissal leaves the loop");
        run_tasks(cmd);
        assert!(closed.get(), "the panel is notified through on_close");
    }

    /// Without a search no row is marked as the top hit, on the home view or
    /// the A–Z list, so Enter has nothing to launch until one is selected.
    #[test]
    fn enter_without_a_search_launches_only_a_selection() {
        let (mut m, wm) = seeded();
        m.open = true;
        for mode in [Mode::Pinned, Mode::AllApps] {
            assert_eq!(m.mode(), mode);
            let first = format!("app_{}", m.results()[0].id);
            assert!(!classes(&view(&m), &first).contains(&"suggested-action".to_string()));
            let _ = update(&mut m, LauncherMsg::SearchActivated);
            assert!(wm.spawns.borrow().is_empty() && m.open, "{mode:?}");
            let _ = update(&mut m, LauncherMsg::AllAppsToggled);
        }
        let _ = update(&mut m, LauncherMsg::MoveDown);
        let _ = update(&mut m, LauncherMsg::SearchActivated);
        assert_eq!(wm.spawns.borrow().len(), 1);
    }

    #[test]
    fn a_failed_launch_reports_a_status_line_and_stays_open() {
        let (mut m, wm) = seeded();
        m.wm = Rc::new(MockWm::failing());
        m.open = true;
        let cmd = update(
            &mut m,
            LauncherMsg::ActivateResult {
                kind: ProviderKind::App,
                id: "music".into(),
            },
        );
        assert_eq!(wm.spawns.borrow().as_slice(), [] as [String; 0]);
        assert_eq!(m.recency.count("music"), 0, "no recency without success");
        assert!(m.open, "a failed launch keeps the menu open");
        assert!(!quits(&cmd));
        let status = m.status.clone().expect("a status line");
        assert!(status.contains("Music"), "names the app: {status}");
        assert!(by_id(&view(&m), "launcher_status").is_some());
    }

    #[test]
    fn activating_an_unknown_id_reports_a_status_line_and_spawns_nothing() {
        let (mut m, wm) = seeded();
        m.open = true;
        let cmd = update(
            &mut m,
            LauncherMsg::ActivateResult {
                kind: ProviderKind::App,
                id: "no-such-app".into(),
            },
        );
        assert!(wm.spawns.borrow().is_empty());
        assert!(m.open);
        assert!(!quits(&cmd));
        assert!(m.status.is_some());
    }

    #[test]
    fn escape_closes_the_launcher() {
        let (mut m, _) = seeded();
        m.open = true;
        let cmd = update(&mut m, LauncherMsg::Close);
        assert!(!m.open);
        assert!(quits(&cmd));
    }

    #[test]
    fn a_row_shows_its_icon_and_the_generic_one_until_it_has_one() {
        let mut m = LauncherModel::new(Rc::new(MockWm::ok()));
        let mut with_icon = entry("a", "Alpha");
        with_icon.image = Some(AppIcon::Named("firefox".into()));
        m.index = DesktopIndex::from_entries(vec![with_icon, entry("b", "Beta")]);
        let v = view(&m);
        let shown = |id: &str| by_id(&v, id).and_then(icon_name);
        assert_eq!(shown("app_a_image").as_deref(), Some("firefox"));
        assert_eq!(shown("app_b_image").as_deref(), Some(GENERIC_APP_ICON));
        // The class the launcher sheet's inset/gap rule targets; dropping it
        // silently returns rows to the 9px base padding and zero icon gap.
        assert!(
            classes(&v, "app_a").contains(&"launcher-entry".to_string()),
            "row buttons carry .launcher-entry so the content rule keeps matching"
        );
    }

    #[test]
    fn letter_jump_selects_on_an_empty_query_and_is_ignored_while_filtering() {
        let (mut m, _) = seeded();
        let _ = update(&mut m, LauncherMsg::LetterJump('m'));
        assert_eq!(m.selected, Some(2), "first app starting with m");
        let _ = update(&mut m, LauncherMsg::SearchChanged("fire".into()));
        let _ = update(&mut m, LauncherMsg::LetterJump('m'));
        assert_eq!(m.selected, None, "typing filters instead; jump stays out");
        let _ = update(&mut m, LauncherMsg::SearchChanged(String::new()));
        let _ = update(&mut m, LauncherMsg::LetterJump('z'));
        assert_eq!(m.selected, None, "no match, no selection");
    }

    /// Spec §3: Power opens a flyout through the context-menu path; the
    /// panel itself carries no power row any more.
    // Mutation check: drop `MenuTarget::Power`'s rows from `menu_body` and
    // the flyout lists nothing; point the click at another target and the
    // first assertion fails.
    #[test]
    fn the_power_flyout_lists_five_actions_and_dispatches_each() {
        use icedtea_ui::view::EventKind;
        let (mut m, _) = seeded();
        let v = view(&m);
        let click = by_id(&v, "launcher_power")
            .expect("the rail's Power button")
            .handlers
            .fire_unit(EventKind::Click)
            .expect("Power folds a message");
        assert!(
            matches!(
                &click,
                LauncherMsg::ContextMenuOpened {
                    target: MenuTarget::Power,
                    ..
                }
            ),
            "Power opens the flyout: {click:?}"
        );
        assert!(
            by_id(&v, "power_lock").is_none(),
            "no power row in the panel: {:?}",
            "power_lock"
        );
        let _ = update(&mut m, click);
        let flyout = context_menu_view(&m);
        let want = [
            ("power_lock", PowerAction::Lock),
            ("power_logout", PowerAction::Logout),
            ("power_suspend", PowerAction::Suspend),
            ("power_reboot", PowerAction::Reboot),
            ("power_off", PowerAction::PowerOff),
        ];
        assert_eq!(flyout.children.len(), want.len(), "five rows, no more");
        for (id, action) in want {
            let msg = by_id(&flyout, id)
                .unwrap_or_else(|| panic!("#{id} in the flyout"))
                .handlers
                .fire_unit(EventKind::Click);
            assert!(
                matches!(msg, Some(LauncherMsg::Power(got)) if got == action),
                "#{id} dispatches {action:?}"
            );
        }
    }

    /// Spec §3: the rail is four icon buttons, each named by its tooltip
    /// (the accessibility tree's name for an icon-only button).
    // Mutation check: drop a `.tooltip` and its name is missing; swap an
    // icon name and the icon assertion fails.
    #[test]
    fn the_rail_is_four_named_icon_buttons() {
        let (m, _) = seeded();
        let v = view(&m);
        let user = std::env::var("USER").unwrap_or_else(|_| "user".to_string());
        for (id, name, icon) in [
            ("launcher_user", user.as_str(), None),
            ("launcher_rail_files", "Files", Some("folder-symbolic")),
            (
                "launcher_rail_settings",
                "Settings",
                Some("preferences-system-symbolic"),
            ),
            ("launcher_power", "Power", Some("system-shutdown-symbolic")),
        ] {
            let button = by_id(&v, id).unwrap_or_else(|| panic!("#{id}"));
            assert_eq!(button.kind, Kind::Button, "#{id} is a button");
            assert_eq!(
                button.props.str(PropName::Tooltip),
                Some(name),
                "#{id}'s name"
            );
            if icon.is_none() {
                // Its own text is only the initial.
                assert_eq!(button.props.str(PropName::AccessibleName), Some(name));
            }
            if let Some(icon) = icon {
                assert_eq!(
                    icon_name(&button.children[0]),
                    Some(icon.to_string()),
                    "#{id}'s icon"
                );
            }
        }
    }

    /// Press it, and fold the answer once it comes. Returns what each led to.
    fn press_power(
        m: &mut LauncherModel,
        action: PowerAction,
    ) -> (Cmd<LauncherMsg>, Cmd<LauncherMsg>) {
        let (inbox, answers) = icedtea_ui::view::Inbox::new().expect("an inbox");
        m.answers = Some(answers);
        let pressed = update(m, LauncherMsg::Power(action));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let answer = loop {
            assert!(std::time::Instant::now() < deadline, "no answer");
            match inbox.try_recv() {
                Some(answer) => break answer,
                None => std::thread::sleep(std::time::Duration::from_millis(5)),
            }
        };
        (pressed, update(m, answer))
    }

    /// The session daemon is asked on a thread of its own. The menu can be used meanwhile, but
    /// for another power action, and says that it was given up.
    // Mutation check: run it in `update`; do not look at what is under way; say "Could not" of a
    // timeout.
    #[test]
    fn a_session_daemon_that_hangs_does_not_hold_up_the_menu() {
        static RUNS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        fn hangs(_: &str, _: &[&str]) -> std::io::Result<()> {
            RUNS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(700));
            Err(std::io::ErrorKind::TimedOut.into())
        }
        let (mut m, _) = seeded();
        m.open = true;
        m.power_run = hangs;
        let (inbox, answers) = icedtea_ui::view::Inbox::new().expect("an inbox");
        m.answers = Some(answers);
        let start = std::time::Instant::now();
        let _ = update(&mut m, LauncherMsg::Power(PowerAction::Suspend));
        let _ = update(&mut m, LauncherMsg::Power(PowerAction::PowerOff));
        let _ = update(&mut m, LauncherMsg::SearchChanged("fire".into()));
        assert!(inbox.try_recv().is_none(), "it was waited for");
        assert!(start.elapsed() < std::time::Duration::from_millis(600));
        assert_eq!(
            m.status_line(),
            Some(power_waiting_message(PowerAction::Suspend))
        );
        let answer = loop {
            assert!(start.elapsed() < std::time::Duration::from_secs(20));
            match inbox.try_recv() {
                Some(answer) => break answer,
                None => std::thread::sleep(std::time::Duration::from_millis(5)),
            }
        };
        let _ = update(&mut m, answer);
        assert!(m.open);
        let status = m.status.clone().expect("a status line");
        assert!(status.contains("suspend"), "{status}");
        assert!(status.contains("given up"), "{status}");
        assert!(!status.contains("Could not"), "{status}");
        assert_eq!(RUNS.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// The pins come while the menu is open, and something was pinned before.
    // Mutation check: take the snapshot after the early pins are back, or set it at the start.
    #[test]
    fn pins_that_come_late_are_joined_by_those_made_before() {
        let (mut m, _) = seeded();
        m.pins = PinStore::default();
        m.tiles = TileStore::default();
        let opened = Rc::clone(&m.opened);
        let _ = update(&mut m, LauncherMsg::SetPinned("early".into(), true));
        assert!(
            opened.borrow().is_none(),
            "there is nothing to write back to"
        );
        let launcher = icedtea_registry_schema::LauncherConfig {
            pinned: vec!["stored".to_string()],
            taskbar_pinned: vec!["bar".to_string()],
            ..Default::default()
        };
        let loaded = Loaded {
            launcher: launcher.clone(),
            terminal: Some("foot".to_string()),
            ..Loaded::default()
        };
        let _ = update(&mut m, LauncherMsg::ConfigCame(std::sync::Arc::new(loaded)));
        assert_eq!(m.snapshot().pinned, ["stored", "early"]);
        assert_eq!(m.snapshot().taskbar_pinned, ["bar"]);
        assert_eq!(m.terminal, "foot");
        assert_eq!(opened.borrow().as_ref(), Some(&launcher));
    }

    // Mutation check: say nothing; say so of the results; never stop saying it.
    #[test]
    fn a_menu_that_waits_for_its_pins_says_so() {
        let title = |m: &LauncherModel| {
            let v = view(m);
            let title = by_id(&v, "launcher_content_title").expect("a title");
            title.props.str(PropName::Label).expect("text").to_string()
        };
        let (mut m, _) = seeded();
        m.pins = PinStore::default();
        m.tiles = TileStore::default();
        m.waits_for_pins = true;
        assert!(title(&m).starts_with("Apps ") && title(&m).contains("not loaded"));
        m.recency.record("music");
        let _ = update(&mut m, LauncherMsg::SetPinned("music".into(), true));
        assert!(title(&m).starts_with("Pinned ") && title(&m).contains("not loaded"));
        let _ = update(&mut m, LauncherMsg::SearchChanged("fire".into()));
        assert_eq!(title(&m), "Results");
        let _ = update(&mut m, LauncherMsg::SearchChanged(String::new()));
        let launcher = icedtea_registry_schema::LauncherConfig {
            recency: [("music".to_string(), (4, 7))].into(),
            ..Default::default()
        };
        m.config_came(&Loaded {
            launcher,
            ..Loaded::default()
        });
        assert_eq!(title(&m), "Pinned");
        assert_eq!(m.snapshot().recency["music"], (5, 8), "both are counted");
    }

    /// The flyout is over the start of the column, where the status line begins.
    // Mutation check: no margin.
    #[test]
    fn the_power_flyout_does_not_cover_the_status_line() {
        let (mut m, _) = seeded();
        m.status = Some("No answer to suspend. It may still happen.".into());
        for is_open in [false, true] {
            let menu = ContextMenu {
                target: MenuTarget::Power,
                anchor: (0.0, 0.0),
            };
            m.menu = is_open.then_some(menu);
            let v = view(&m);
            let status = by_id(&v, "launcher_status").expect("the status line");
            let Some(icedtea_ui::view::Prop::Edges([_, _, _, left])) =
                status.props.get(PropName::Margin)
            else {
                panic!("it has a margin");
            };
            assert_eq!(*left >= MENU_WIDTH as i32, is_open);
        }
    }

    /// The menu opened with no pins, and they come while its context menu is up.
    // Mutation check: go by how it is when the item is pressed.
    #[test]
    fn a_pin_item_does_what_it_says_whatever_came_meanwhile() {
        use icedtea_ui::view::EventKind;
        let label = |item: &View<LauncherMsg>| {
            let mut texts = vec![item];
            let mut found = Vec::new();
            while let Some(view) = texts.pop() {
                found.extend(view.props.str(PropName::Text).map(str::to_string));
                found.extend(view.props.str(PropName::Label).map(str::to_string));
                texts.extend(&view.children);
            }
            found.join(" ")
        };
        for is_pinned in [false, true] {
            let (mut m, _) = seeded();
            m.pins = PinStore::default();
            if is_pinned {
                m.pins.pin("music");
            }
            m.menu = Some(ContextMenu {
                target: MenuTarget::App { id: "music".into() },
                anchor: (0.0, 0.0),
            });
            let menu = context_menu_view(&m);
            let item = by_id(&menu, "menu_pin_start").expect("the item");
            let says = if is_pinned {
                "Unpin from Start"
            } else {
                "Pin to Start"
            };
            assert_eq!(label(item), says);
            let msg = item.handlers.fire_unit(EventKind::Click).expect("a click");
            let launcher = icedtea_registry_schema::LauncherConfig {
                pinned: vec!["music".to_string()],
                ..Default::default()
            };
            let loaded = Loaded {
                launcher,
                ..Loaded::default()
            };
            let _ = update(&mut m, LauncherMsg::ConfigCame(std::sync::Arc::new(loaded)));
            let _ = update(&mut m, msg);
            assert_eq!(m.pins.is_pinned("music"), !is_pinned);
        }
    }

    /// How often each app was opened comes with the pins, and puts the results in another order.
    /// Enter opens what it would have before.
    // Mutation checks: select nothing; keep the number of the row; do so only for what the
    // arrows selected; mark the top hit as selected though it still is it.
    #[test]
    fn enter_opens_the_same_result_after_the_settings_came() {
        let loaded = |app: &str| {
            let launcher = icedtea_registry_schema::LauncherConfig {
                recency: [(app.to_string(), (50, 1))].into(),
                ..Default::default()
            };
            LauncherMsg::ConfigCame(std::sync::Arc::new(Loaded {
                launcher,
                ..Loaded::default()
            }))
        };
        for down in [0, 1, 2] {
            for favourite in ["firefox", "firetools"] {
                let (mut m, wm) = seeded();
                let _ = update(&mut m, LauncherMsg::SearchFocused(true));
                let _ = update(&mut m, LauncherMsg::SearchChanged("fire".into()));
                for _ in 0..down {
                    let _ = update(&mut m, LauncherMsg::MoveDown);
                }
                let ids = |m: &LauncherModel| -> Vec<String> {
                    m.results().into_iter().map(|it| it.id).collect()
                };
                let before = ids(&m);
                assert_eq!(before.len(), 2, "{before:?}");
                let at = m.selected.unwrap_or(0);
                let had_none = m.selected.is_none();
                let selections = m.selections;
                let _ = update(&mut m, loaded(favourite));
                assert_eq!(ids(&m)[0], favourite, "control");
                assert_ne!(m.selections, selections, "the list scrolls to it");
                if had_none {
                    assert_eq!(m.selected.is_none(), before[0] == favourite);
                }
                let _ = update(&mut m, LauncherMsg::ActivateSelected);
                assert_eq!(*wm.spawns.borrow(), [before[at].clone()]);
            }
        }
        let (mut m, wm) = seeded();
        let _ = update(&mut m, loaded("music"));
        let _ = update(&mut m, LauncherMsg::ActivateSelected);
        assert!(wm.spawns.borrow().is_empty(), "nothing was selected");
    }

    /// The menu was closed, and another one is open, while the session daemon has yet to answer.
    /// That one says so, asks for nothing else, and hears how it went, without being closed for it.
    // Mutation checks: have each menu know only of its own; answer only the menu that asked;
    // close the one that is open; leave the line; never let go of it; log out all the same.
    #[test]
    fn there_is_one_power_action_at_a_time_in_all_menus() {
        use std::sync::atomic::{AtomicU32, Ordering};
        static RUNS: AtomicU32 = AtomicU32::new(0);
        static MAY_END: AtomicU32 = AtomicU32::new(0);
        fn slow(_: &str, args: &[&str]) -> std::io::Result<()> {
            let run = RUNS.fetch_add(1, Ordering::SeqCst);
            while MAY_END.load(Ordering::SeqCst) <= run {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            match args {
                ["suspend"] => Ok(()),
                _ => Err(std::io::Error::other("refused")),
            }
        }
        let power = PowerLine::default();
        let wm = Rc::new(MockWm::ok());
        let open = || {
            let (inbox, answers) = icedtea_ui::view::Inbox::new().expect("an inbox");
            let mut m = model_of_menu(wm.clone(), "bottom", &power, answers);
            m.power_run = slow;
            m.dirs = Vec::new();
            m.open();
            (m, inbox)
        };
        let next = |inbox: &icedtea_ui::view::Inbox<LauncherMsg>| {
            let start = std::time::Instant::now();
            loop {
                assert!(start.elapsed().as_secs() < 20, "no answer");
                match inbox.try_recv() {
                    Some(answer) => break answer,
                    None => std::thread::sleep(std::time::Duration::from_millis(5)),
                }
            }
        };
        let (mut first, gone) = open();
        assert_eq!(first.status_line(), None);
        let _ = update(&mut first, LauncherMsg::Power(PowerAction::Suspend));
        let _ = update(&mut first, LauncherMsg::Close);
        drop((first, gone));

        let (mut second, inbox) = open();
        let waits = Some(power_waiting_message(PowerAction::Suspend));
        assert_eq!(second.status_line(), waits);
        let _ = update(&mut second, LauncherMsg::Power(PowerAction::PowerOff));
        assert_eq!(second.status_line(), waits);
        // Nor does the session end under it.
        for _ in 0..2 {
            let _ = update(&mut second, LauncherMsg::Power(PowerAction::Logout));
            assert_eq!(second.status_line(), waits);
        }
        MAY_END.store(1, Ordering::SeqCst);
        let cmd = update(&mut second, next(&inbox));
        assert!(
            second.open && !quits(&cmd),
            "it was opened for something else"
        );
        assert_eq!(second.status_line(), None);
        assert_eq!(RUNS.load(Ordering::SeqCst), 1);

        let _ = update(&mut second, LauncherMsg::Power(PowerAction::PowerOff));
        drop((second, inbox));
        let (mut third, inbox) = open();
        MAY_END.store(2, Ordering::SeqCst);
        let _ = update(&mut third, next(&inbox));
        let status = third.status.clone().expect("a line");
        assert!(status.contains("refused"), "{status}");
        assert_eq!(RUNS.load(Ordering::SeqCst), 2);
        let (fourth, _inbox) = open();
        assert_eq!(fourth.status_line(), None, "it is over");
    }

    /// A lock may wait for as long as the session daemon hangs. It is no reason not to log out,
    /// and whatever else is waited for is none not to lock.
    // Mutation checks: have a lock take the line; have it wait for the line.
    #[test]
    fn a_lock_that_waits_holds_up_nothing_and_waits_for_nothing() {
        use std::sync::atomic::{AtomicU32, Ordering};
        static LOCKS: AtomicU32 = AtomicU32::new(0);
        fn hangs(_: &str, args: &[&str]) -> std::io::Result<()> {
            if args == ["lock"] {
                LOCKS.fetch_add(1, Ordering::SeqCst);
            }
            loop {
                std::thread::park();
            }
        }
        let (mut m, _) = seeded();
        m.open = true;
        m.power_run = hangs;
        let _ = update(&mut m, LauncherMsg::Power(PowerAction::Lock));
        assert_eq!(m.power_waits_for(), None);
        let _ = update(&mut m, LauncherMsg::Power(PowerAction::Suspend));
        assert_eq!(m.power_waits_for(), Some(PowerAction::Suspend));
        let _ = update(&mut m, LauncherMsg::Power(PowerAction::Lock));
        assert_eq!(m.power_waits_for(), Some(PowerAction::Suspend));
        let start = std::time::Instant::now();
        while LOCKS.load(Ordering::SeqCst) < 2 {
            assert!(start.elapsed().as_secs() < 20, "it was not asked for");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// The screen that locks closes the menu, and not the answer to who asked. That of anything
    /// else does so in the menu that has asked, whatever became of a lock.
    // Mutation checks: close with a lock; wait for that before closing; close any menu.
    #[test]
    fn a_lock_is_no_reason_of_the_menu_to_close_or_to_stay() {
        use PowerAction::{Lock, Suspend};
        fn hangs(_: &str, _: &[&str]) -> std::io::Result<()> {
            loop {
                std::thread::park();
            }
        }
        for (asks, closes) in [(&[Lock, Suspend][..], true), (&[Lock], false)] {
            for answer in [None, Some(Ok(())), Some(Err("refused".to_string()))] {
                let (mut m, _) = seeded();
                m.open = true;
                m.power_run = hangs;
                for ask in asks {
                    let _ = update(&mut m, LauncherMsg::Power(*ask));
                }
                if let Some(answer) = answer {
                    let says = answer.clone().err();
                    let cmd = update(&mut m, LauncherMsg::PowerAnswered(Lock, answer));
                    assert!(m.open && !quits(&cmd));
                    assert_eq!(m.status, says);
                }
                let cmd = update(&mut m, LauncherMsg::PowerAnswered(Suspend, Ok(())));
                assert_eq!(quits(&cmd), closes, "{asks:?}");
            }
        }
    }

    /// The line says what is so: that the changes are not saved only as long as they are not, and
    /// not in the place of a power action that is waited for. The user did none of that.
    // Mutation checks: keep what was said; let it come first; have it disarm the log out.
    #[test]
    fn whether_the_pins_are_saved_is_said_for_as_long_as_it_is_so() {
        let (mut m, _) = seeded();
        m.open = true;
        let fails = Saving::Fails.text();
        assert!(fails.is_some());
        let _ = update(&mut m, LauncherMsg::Power(PowerAction::Logout));
        let _ = update(&mut m, LauncherMsg::Saving(Saving::Fails));
        assert!(m.logout_armed.get(), "it asked for the second press");
        assert_eq!(m.status_line(), fails);
        m.power.lock().unwrap().waits_for = Some(PowerAction::Suspend);
        let waits = Some(power_waiting_message(PowerAction::Suspend));
        assert_eq!(m.status_line(), waits);
        m.power.lock().unwrap().waits_for = None;
        assert_eq!(m.status_line(), fails);
        let _ = update(&mut m, LauncherMsg::Saving(Saving::Works));
        assert_eq!(m.status_line(), None);
        assert!(by_id(&view(&m), "launcher_status").is_none());
    }

    /// Whatever the registry does by itself, before the menu is there or while it is open.
    // Mutation checks: drop what is refused when the settings come; have the next news take its
    // place; keep it when the user changes something.
    #[test]
    fn a_refusal_is_said_until_the_user_changes_something() {
        let refused = Saving::Refused("no room".to_string());
        let loaded = |saving: &Saving| Loaded {
            saving: saving.clone(),
            ..Loaded::default()
        };
        for is_open in [false, true] {
            let (mut m, _) = seeded();
            m.on_persist = Some(Rc::new(|_| {}));
            if is_open {
                let _ = update(&mut m, LauncherMsg::Saving(refused.clone()));
                let _ = update(
                    &mut m,
                    LauncherMsg::ConfigCame(loaded(&Saving::Works).into()),
                );
            } else {
                m.config_came(&loaded(&refused));
            }
            for next in [Saving::Fails, Saving::Works, Saving::Fails] {
                assert_eq!(m.status_line(), refused.text());
                let _ = update(&mut m, LauncherMsg::Saving(next));
            }
            let _ = update(&mut m, LauncherMsg::PinToTaskbar("music".into()));
            assert_eq!(m.status_line(), Saving::Fails.text());
        }
    }

    #[test]
    fn power_cli_success_closes_the_menu() {
        let (mut m, wm) = seeded();
        m.open = true;
        m.power_run = ok_power;
        let (_, cmd) = press_power(&mut m, PowerAction::Suspend);
        assert!(!m.open, "a successful power action dismisses the menu");
        assert!(quits(&cmd), "dismissal leaves the loop");
        assert!(m.status.is_none(), "no status line on success");
        assert!(
            wm.spawns.borrow().is_empty(),
            "no launch from the power row"
        );
    }

    #[test]
    fn power_cli_failure_reports_a_status_line_and_stays_open() {
        let (mut m, _) = seeded();
        m.open = true;
        m.power_run = denied_power;
        m.menu = Some(ContextMenu {
            target: MenuTarget::Power,
            anchor: (0.0, 0.0),
        });
        let (_, cmd) = press_power(&mut m, PowerAction::Suspend);
        assert!(m.menu.is_none(), "the flyout is not in the status' way");
        assert!(m.open, "a failed power action keeps the menu open");
        assert!(!quits(&cmd));
        let status = m.status.clone().expect("a status line");
        assert!(
            status.contains("suspend") && status.contains("permission denied"),
            "names the action and the cause: {status}"
        );
        assert!(by_id(&view(&m), "launcher_status").is_some());
    }

    /// The real [`run_power_command`] against stub executables: hermetic
    /// exit-code mapping with no external deps. The stubs are data files
    /// (temp-dir `#!/bin/sh` scripts, `exit 0` / `exit 3`) executed through
    /// the real exec path; the missing-binary case is a nonexistent path.
    /// Success maps to `Ok`, any non-zero exit or io failure to `Err`.
    #[test]
    fn power_real_runner_maps_exit_codes_hermetically() {
        use std::os::unix::fs::PermissionsExt as _;
        use std::sync::atomic::{AtomicU64, Ordering};

        static COUNT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "icedtea-power-{}-{}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).expect("power temp dir");

        fn stub(dir: &std::path::Path, name: &str, code: u8) -> String {
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\nexit {code}\n")).expect("stub script");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("stub executable");
            path.to_string_lossy().into_owned()
        }

        let ok = stub(&dir, "ok.sh", 0);
        let denied = stub(&dir, "denied.sh", 3);
        assert!(run_power_command(&ok, &[]).is_ok(), "exit 0 is success");
        assert!(
            run_power_command(&denied, &[]).is_err(),
            "exit 3 is a refusal"
        );
        for (code, says) in [
            (
                icedtea_contract::SESSION_CLI_NO_ANSWER,
                power_silent_message as fn(PowerAction) -> String,
            ),
            (icedtea_contract::SESSION_CLI_EARLIER, power_earlier_message),
            (icedtea_contract::SESSION_CLI_GAVE_UP, power_timeout_message),
        ] {
            let late = stub(&dir, &format!("late-{code}.sh"), code);
            let err = run_power_command(&late, &[]).expect_err("no answer");
            let action = PowerAction::Suspend;
            assert_eq!(power_failure(action, &err), says(action));
        }
        let fails = stub(&dir, "fails.sh", 1);
        let answer = icedtea_contract::SESSION_CLI_ANSWER;
        let no_answer = format!("{fails} exited with exit status: 1");
        for (says, line) in [
            (
                format!("It may still lock.\n{answer}1 Nobody is there to do it.\nBye.\n"),
                "Nobody is there to do it.",
            ),
            ("thread panicked\n".to_string(), &*no_answer),
            (String::new(), &*no_answer),
        ] {
            let script = format!("#!/bin/sh\nprintf '%s' '{says}' >&2\nexit 1\n");
            std::fs::write(&fails, script).expect("stub script");
            let err = run_power_command(&fails, &[]).expect_err("it fails");
            let shown = power_failure(PowerAction::PowerOff, &err);
            assert_eq!(shown, format!("Could not shut down: {line}"));
        }
        // It says so before it tells the user, which nobody waits for.
        let late = stub(&dir, "late.sh", 0);
        let done = dir.join("told");
        let code = icedtea_contract::SESSION_CLI_NO_ANSWER;
        let script = format!(
            "#!/bin/sh\necho '{answer}{code} ' >&2\nsleep 1\necho more >&2\n: > {}\nexit {code}\n",
            done.display()
        );
        std::fs::write(&late, script).expect("stub script");
        let err = run_power_command(&late, &[]).expect_err("no answer");
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        assert!(!done.exists(), "it was waited for");
        let start = std::time::Instant::now();
        while !done.exists() {
            assert!(start.elapsed().as_secs() < 20, "it did not live to tell");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // It has a limit of its own, and the line is not free before it has ended.
        let slow = stub(&dir, "slow.sh", 0);
        let done = dir.join("done");
        let script = format!("#!/bin/sh\nsleep 2\n: > {}\n", done.display());
        std::fs::write(&slow, script).expect("stub script");
        run_power_command(&slow, &[]).expect("it ends well");
        assert!(done.exists(), "it was not waited for");
        assert!(
            run_power_command(&dir.join("no-such-binary").to_string_lossy(), &[]).is_err(),
            "a missing binary is an io failure, never a panic"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Each pin is stored as it is made: the session may end with the menu still open. What was
    /// launched is counted once all the same, also in a menu that has no pins yet.
    // Mutation checks: store with the close alone; store in a menu that has no pins yet; count
    // from what the menu opened with each time.
    #[test]
    fn what_is_pinned_is_stored_before_the_menu_closes() {
        type Do = fn() -> LauncherMsg;
        type Is = fn(&icedtea_registry_schema::LauncherConfig) -> bool;
        let id = || "music".to_string();
        let cases: [(Do, Is); 5] = [
            (
                || LauncherMsg::SetPinned("music".into(), true),
                |now| now.pinned.contains(&"music".to_string()),
            ),
            (
                || LauncherMsg::SetPinned("music".into(), false),
                |now| !now.pinned.contains(&"music".to_string()),
            ),
            (
                || LauncherMsg::PinToTaskbar("music".into()),
                |now| now.taskbar_pinned == ["music"],
            ),
            (
                || LauncherMsg::UnpinFromTaskbar("music".into()),
                |now| now.taskbar_pinned.is_empty(),
            ),
            (
                || LauncherMsg::UnpinFromStart("firefox".into()),
                |now| {
                    let mut tiles = now.tile_groups.iter().flat_map(|group| &group.ids);
                    !tiles.any(|tile| tile == "firefox")
                },
            ),
        ];
        let memory = icedtea_registry::Store::in_memory(icedtea_registry_schema::schema());
        let memory = std::sync::Arc::new(std::sync::Mutex::new(memory.expect("a store")));
        let registry = icedtea_registry::Registry::direct(memory);
        let (mut m, _) = seeded();
        m.snapshot().save(&registry).expect("save");
        let (bar, told) = std::sync::mpsc::channel();
        let store = {
            let registry = registry.clone();
            let tell_bar = move |pins: &[String]| drop(bar.send(pins.to_vec()));
            MenuStore::new(move || Ok(registry.clone()), tell_bar)
        };
        let (_inbox, tx) = icedtea_ui::view::Inbox::new().expect("an inbox");
        let stored = || {
            let start = std::time::Instant::now();
            loop {
                if let Some(loaded) = store.load(tx.clone()) {
                    break loaded.launcher;
                }
                assert!(start.elapsed().as_secs() < 20, "it does not answer");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        let mut in_bar = stored().taskbar_pinned;
        let soon = std::time::Duration::from_secs(20);
        assert_eq!(told.recv_timeout(soon).as_ref(), Ok(&in_bar));
        *m.opened.borrow_mut() = Some(m.snapshot());
        m.on_persist = Some(write_back(store.clone(), m.opened.clone()));
        for (msg, is_stored) in cases {
            let _ = update(&mut m, msg());
            let now = stored();
            assert!(is_stored(&now), "{:?}: {now:?}", msg());
            if now.taskbar_pinned != in_bar {
                in_bar = now.taskbar_pinned;
                assert_eq!(told.recv_timeout(soon).as_ref(), Ok(&in_bar));
            }
        }
        let launch = || LauncherMsg::ActivateResult {
            kind: ProviderKind::App,
            id: "music".into(),
        };
        let _ = update(&mut m, launch());
        assert_eq!(stored().recency["music"].0, 1);

        // The next menu has nothing of that yet.
        let (mut late, _) = seeded();
        late.on_persist = Some(write_back(store.clone(), late.opened.clone()));
        let _ = update(&mut late, LauncherMsg::SetPinned(id(), true));
        assert!(!stored().pinned.contains(&id()), "it waits for the others");
        let there = Loaded {
            launcher: stored(),
            ..Loaded::default()
        };
        let _ = update(&mut late, LauncherMsg::ConfigCame(there.into()));
        assert!(stored().pinned.contains(&id()));
        let _ = update(&mut late, launch());
        assert_eq!(stored().recency["music"].0, 2);
    }

    /// The registry does not take a pin: one too many, or what it has of the pins is damaged. The
    /// menu that is open and the bar go back to what is stored. What the user does next is saved,
    /// and not refused with what they see no more of.
    // Mutation checks: tell the menu nothing, or the bar; take what was left out for stored; have
    // the menu drop what was changed since.
    #[test]
    fn a_change_that_is_dropped_is_gone_from_the_menu_and_the_bar() {
        use icedtea_registry_schema::launcher::{PINNED, TASKBAR_PINNED, recency_path};
        let full: Vec<String> = (0..icedtea_registry::limits::MAX_LIST_LEN)
            .map(|i| format!("app{i}"))
            .collect();
        for damaged in [&[][..], &[PINNED, TASKBAR_PINNED]] {
            let store = icedtea_registry::Store::in_memory(icedtea_registry_schema::schema());
            let store = store.expect("a store");
            let pins = match damaged {
                [] => full.clone(),
                _ => Vec::new(),
            };
            for path in damaged {
                store.set_raw(path, &[250, 1]).expect("a damaged value");
            }
            let memory = std::sync::Arc::new(std::sync::Mutex::new(store));
            let registry = icedtea_registry::Registry::direct(memory);
            if damaged.is_empty() {
                let config = LauncherConfig {
                    pinned: full.clone(),
                    taskbar_pinned: full.clone(),
                    ..Default::default()
                };
                config.save(&registry).expect("save");
            }
            let stored = || LauncherConfig::load(&registry).expect("load");
            let connect = registry.clone();
            let bar = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let told = std::sync::Arc::clone(&bar);
            let tell_bar = move |pins: &[String]| *told.lock().expect("the bar") = pins.to_vec();
            let store = MenuStore::new(move || Ok(connect.clone()), tell_bar);
            let (inbox, tx) = icedtea_ui::view::Inbox::new().expect("an inbox");
            let wait_for = |what: &str, is_so: &mut dyn FnMut() -> bool| {
                let start = std::time::Instant::now();
                while !is_so() {
                    assert!(start.elapsed().as_secs() < 20, "{what}");
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            };
            let mut loaded = None;
            wait_for("no pins", &mut || {
                loaded = store.load(tx.clone());
                loaded.is_some()
            });
            while inbox.try_recv().is_some() {}
            let (mut m, _) = seeded();
            m.reset(&loaded.expect("the pins").launcher);
            m.on_persist = Some(write_back(store.clone(), m.opened.clone()));

            let hear = |m: &mut LauncherModel| {
                let mut news = None;
                wait_for("nobody is told", &mut || {
                    news = inbox.try_recv();
                    news.is_some()
                });
                let news = news.expect("news");
                let has_changed = matches!(news, LauncherMsg::StoreChanged(_));
                let _ = update(m, news);
                has_changed
            };
            for pin in [
                LauncherMsg::SetPinned("music".into(), true),
                LauncherMsg::PinToTaskbar("music".into()),
            ] {
                let _ = update(&mut m, pin);
                while !hear(&mut m) {}
                let text = m.status_line().expect("it is said");
                assert!(text.contains("cannot be saved"), "{text}");
                assert_eq!(m.snapshot().pinned, pins);
                assert_eq!(m.snapshot().taskbar_pinned, pins);
                assert_eq!(
                    m.snapshot(),
                    m.opened.borrow().clone().expect("it is known")
                );
            }
            wait_for("the bar still has it", &mut || {
                *bar.lock().expect("the bar") == pins
            });

            // What was damaged is cleared, and what was full has room.
            for path in damaged {
                registry.unset(path).expect("unset");
            }
            let _ = update(&mut m, LauncherMsg::SetPinned("app0".into(), false));
            let _ = update(&mut m, LauncherMsg::SetPinned("music".into(), true));
            assert_eq!(m.status_line(), None, "that was of the change before");
            wait_for("it is not saved", &mut || {
                stored().pinned.last().is_some_and(|last| last == "music")
            });

            // The menu was changed again before it hears of it.
            let before = m.snapshot();
            let _ = update(&mut m, LauncherMsg::SetPinned("files".into(), false));
            let now = m.snapshot();
            let old = LauncherConfig {
                pinned: vec!["old".into()],
                ..before.clone()
            };
            let news = LauncherMsg::StoreChanged((old, LauncherConfig::default()).into());
            let _ = update(&mut m, news);
            assert_eq!(m.snapshot().pinned, now.pinned);
        }

        // Of the launches, all but the damaged one is stored.
        let store = icedtea_registry::Store::in_memory(icedtea_registry_schema::schema());
        let store = store.expect("a store");
        store.set_raw(&recency_path("bad"), &[250, 1]).expect("set");
        let memory = std::sync::Arc::new(std::sync::Mutex::new(store));
        let registry = icedtea_registry::Registry::direct(memory);
        let connect = registry.clone();
        let store = MenuStore::new(move || Ok(connect.clone()), |_| {});
        let (_inbox, tx) = icedtea_ui::view::Inbox::new().expect("an inbox");
        let launched = LauncherConfig {
            recency: ["bad", "good"].map(|id| (id.to_string(), (1, 1))).into(),
            ..Default::default()
        };
        store.join(&launched);
        let good = LauncherConfig {
            recency: [("good".to_string(), (1, 1))].into(),
            ..Default::default()
        };
        let start = std::time::Instant::now();
        while store
            .load(tx.clone())
            .is_none_or(|loaded| loaded.launcher != good)
        {
            assert!(start.elapsed().as_secs() < 20, "it is not dropped");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(LauncherConfig::load(&registry).expect("load"), good);
    }

    #[test]
    fn close_persists_pins_tiles_and_recency_for_reopen() {
        let (mut m, _) = seeded();
        let saved: Rc<RefCell<Vec<icedtea_registry_schema::LauncherConfig>>> =
            Rc::new(RefCell::new(Vec::new()));
        let probe = saved.clone();
        m.on_persist = Some(Rc::new(move |cfg| probe.borrow_mut().push(cfg)));
        // One pin mutation, then one recorded launch whose success closes
        // the menu — the close is what writes back.
        let _ = update(&mut m, LauncherMsg::SetPinned("music".into(), true));
        m.open = true;
        let _ = update(
            &mut m,
            LauncherMsg::ActivateResult {
                kind: ProviderKind::App,
                id: "firefox".into(),
            },
        );
        // One that was sent before the menu was gone.
        let _ = update(&mut m, LauncherMsg::Close);
        let snapshots = saved.borrow();
        assert_eq!(snapshots.len(), 1, "one menu, one write-back");
        let cfg = &snapshots[0];
        assert!(
            cfg.pinned.contains(&"music".to_string()),
            "pins persist: {:?}",
            cfg.pinned
        );
        assert!(
            cfg.tile_groups.iter().any(|g| g.name == "Web"),
            "tiles round-trip: {:?}",
            cfg.tile_groups
        );
        assert_eq!(
            cfg.recency.get("firefox").map(|(count, _)| *count),
            Some(1),
            "recency persists: {:?}",
            cfg.recency
        );
    }

    #[test]
    fn power_logout_needs_a_confirm_press_then_quits_and_closes() {
        let (mut m, _) = seeded();
        m.open = true;
        m.power_run = ok_power;
        // First press arms: no quit, and the menu stays open.
        let cmd = update(&mut m, LauncherMsg::Power(PowerAction::Logout));
        assert!(m.asked.is_empty(), "the first press only arms");
        assert!(m.open, "arming keeps the menu open");
        assert!(!quits(&cmd));
        assert!(m.logout_armed.get());
        // An intervening message disarms: the next press arms anew.
        let _ = update(&mut m, LauncherMsg::SearchChanged("x".into()));
        let _ = update(&mut m, LauncherMsg::Power(PowerAction::Logout));
        assert!(m.asked.is_empty(), "disarmed by the typing; arms again");
        // Second consecutive press quits.
        let (_, cmd) = press_power(&mut m, PowerAction::Logout);
        assert!(!m.open, "logout dismisses the menu");
        assert!(quits(&cmd), "dismissal leaves the loop");
    }

    #[test]
    fn power_logout_refused_quit_reports_a_status_line_and_stays_open() {
        let (mut m, _) = seeded();
        m.power_run = denied_power;
        m.open = true;
        m.menu = Some(ContextMenu {
            target: MenuTarget::Power,
            anchor: (0.0, 0.0),
        });
        let _ = update(&mut m, LauncherMsg::Power(PowerAction::Logout));
        let (_, cmd) = press_power(&mut m, PowerAction::Logout);
        assert!(m.menu.is_none(), "the flyout is not in the status' way");
        assert!(m.open, "a refused logout keeps the menu open");
        assert!(!quits(&cmd));
        let status = m.status.clone().expect("a status line");
        assert!(status.contains("log out"), "names the action: {status}");
        assert!(by_id(&view(&m), "launcher_status").is_some());
    }

    #[test]
    fn seed_loads_pins_tiles_and_recency_from_config() {
        use std::collections::HashMap;
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        let mut recency = HashMap::new();
        recency.insert("music".to_string(), (3u64, 7u64));
        m.seed(&icedtea_registry_schema::LauncherConfig {
            pinned: vec!["music".to_string()],
            tile_groups: vec![icedtea_registry_schema::TileGroup {
                name: "Media".to_string(),
                ids: vec!["music".to_string()],
                size: 2,
            }],
            recency,
            taskbar_pinned: Vec::new(),
        });
        assert!(m.pins.is_pinned("music"));
        let groups = m.tiles.groups();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].name, "Media");
        assert_eq!(groups[0].size, 2);
        assert_eq!(m.recency.count("music"), 3);
    }

    #[test]
    fn seed_loads_taskbar_pins_from_config() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        m.seed(&icedtea_registry_schema::LauncherConfig {
            pinned: Vec::new(),
            tile_groups: Vec::new(),
            recency: std::collections::HashMap::new(),
            taskbar_pinned: vec!["firefox".to_string()],
        });
        assert!(
            m.taskbar_pins().is_pinned("firefox"),
            "the seeded config's taskbar pins reach the store"
        );
    }

    #[test]
    fn close_persists_taskbar_pins_through_the_write_back() {
        let (mut m, _) = seeded();
        let saved: Rc<RefCell<Vec<icedtea_registry_schema::LauncherConfig>>> =
            Rc::new(RefCell::new(Vec::new()));
        let probe = saved.clone();
        m.on_persist = Some(Rc::new(move |cfg| probe.borrow_mut().push(cfg)));
        m.open = true;
        let _ = update(&mut m, LauncherMsg::PinToTaskbar("firefox".into()));
        let _ = update(&mut m, LauncherMsg::Close);
        let snapshots = saved.borrow();
        assert_eq!(snapshots.len(), 1, "one close, one write-back");
        assert_eq!(
            snapshots[0].taskbar_pinned,
            vec!["firefox".to_string()],
            "a taskbar pin persists: {:?}",
            snapshots[0].taskbar_pinned
        );
    }

    #[test]
    fn tile_buttons_scale_with_their_group_size() {
        let (m, _) = seeded();
        let v = view(&m);
        assert!(by_id(&v, "tile_group_Web").is_some());
        // firefox sits in a size-2 group: its tile is two units wide.
        let width = by_id(&v, "tile_firefox")
            .expect("tile")
            .props
            .int(PropName::WidthRequest, 0);
        assert_eq!(
            width,
            i64::from(2 * TILE_PX + TILE_GAP_PX - TILE_CHROME_PX),
            "tile width follows TileGroup.size, gap included"
        );
    }

    #[test]
    fn tile_size_zero_clamps_to_one_unit_instead_of_vanishing() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        m.index = DesktopIndex::from_entries(vec![entry("music", "Music")]);
        // A 0 span in hand-editable redb: the seed clamps it to one unit,
        // so the tile still paints instead of collapsing to zero width.
        m.seed(&icedtea_registry_schema::LauncherConfig {
            pinned: Vec::new(),
            tile_groups: vec![icedtea_registry_schema::TileGroup {
                name: "Media".to_string(),
                ids: vec!["music".to_string()],
                size: 0,
            }],
            recency: std::collections::HashMap::new(),
            taskbar_pinned: Vec::new(),
        });
        assert_eq!(
            m.tiles.groups()[0].size,
            1,
            "a 0 span cannot persist into the store"
        );
        let width = by_id(&view(&m), "tile_music")
            .expect("tile")
            .props
            .int(PropName::WidthRequest, 0);
        assert_eq!(
            width,
            i64::from(TILE_PX - TILE_CHROME_PX),
            "a clamped tile is one unit wide"
        );
    }

    /// The tiles `a` to `f` in one group, which are two rows, and `x` and `y` in another.
    fn two_groups() -> LauncherModel {
        let mut m = LauncherModel::new(Rc::new(MockWm::ok()));
        let ids = ["a", "b", "c", "d", "e", "f", "x", "y"];
        m.index = DesktopIndex::from_entries(ids.map(|id| entry(id, id)).to_vec());
        let own = |ids: &[&str]| ids.iter().map(ToString::to_string).collect::<Vec<_>>();
        m.tiles.ingest("One", &own(&ids[..6]), 1);
        m.tiles.ingest("Two", &own(&ids[6..]), 1);
        m
    }

    /// The tiles of each group.
    fn order(m: &LauncherModel) -> Vec<String> {
        m.tiles.groups().iter().map(|g| g.ids.concat()).collect()
    }

    /// Have what the node `id` says to `event` done.
    fn say(
        m: &mut LauncherModel,
        id: &str,
        event: impl FnOnce(&icedtea_ui::view::Handlers<LauncherMsg>) -> Option<LauncherMsg>,
    ) {
        let msg = event(&by_id(&view(m), id).expect("it is shown").handlers);
        let _ = update(m, msg.expect("it has a handler"));
    }

    /// Drag the tile of `source` to `at` in the grid of `group`.
    fn drag(m: &mut LauncherModel, source: &str, group: &str, at: (f64, f64)) {
        use icedtea_ui::view::EventKind;
        say(m, &format!("tile_{source}"), |on| {
            on.fire_unit(EventKind::DragStart)
        });
        say(m, &format!("tile_grid_{group}"), |on| {
            on.fire_pair(EventKind::DragMotion, at.0, at.1)
        });
    }

    fn drop_on(m: &mut LauncherModel, group: &str) {
        use icedtea_ui::view::EventKind;
        say(m, &format!("tile_grid_{group}"), |on| {
            on.fire_text(EventKind::Drop, "")
        });
    }

    /// Each line that says where a tile will land.
    fn marks(m: &LauncherModel) -> Vec<String> {
        fn walk(v: &View<LauncherMsg>, out: &mut Vec<String>) {
            if let Some(icedtea_ui::view::Prop::Classes(classes)) = v.props.get(PropName::Classes) {
                let marks = classes
                    .iter()
                    .filter_map(|class| class.strip_prefix("drop-"));
                let id = v.props.str(PropName::Id).unwrap_or_default();
                out.extend(marks.map(|side| format!("{side} {id}")));
            }
            for child in &v.children {
                walk(child, out);
            }
        }
        let mut out = Vec::new();
        walk(&view(m), &mut out);
        out
    }

    /// The half of the tile under the pointer decides, the line says so, and there is none where a
    /// drop would change nothing.
    // Mutation checks: in `TilePlace::at`, `is_after` without the half, or without `index > last`,
    // or no `row`; in `TileDrag::target`, no `own`, or only one of its two places; in
    // `TileStore::place`, `insert_at` not one less.
    #[test]
    fn a_tile_lands_beside_the_half_that_it_is_dropped_on() {
        let (column, row) = (
            f64::from(TILE_PX + TILE_GAP_PX),
            f64::from(TILE_HEIGHT_PX + TILE_GAP_PX),
        );
        let (left, right) = (20.0, f64::from(TILE_PX) - 20.0);
        let cases = [
            ("b", "One", (left, 40.0), "before tile_a", "bacdef xy"),
            // Its right neighbour, and its left one.
            (
                "b",
                "One",
                (2.0 * column + right, 40.0),
                "after tile_c",
                "acbdef xy",
            ),
            ("b", "One", (2.0 * column + left, 40.0), "", "abcdef xy"),
            ("b", "One", (right, 40.0), "", "abcdef xy"),
            // Itself.
            ("b", "One", (column + left, 40.0), "", "abcdef xy"),
            ("b", "One", (column + right, 40.0), "", "abcdef xy"),
            // Between two.
            (
                "f",
                "One",
                (column - 5.0, 40.0),
                "after tile_a",
                "afbcde xy",
            ),
            (
                "f",
                "One",
                (column - 3.0, 40.0),
                "before tile_b",
                "afbcde xy",
            ),
            // The end of a row, and beside it.
            (
                "a",
                "One",
                (3.0 * column + right, 40.0),
                "after tile_d",
                "bcdaef xy",
            ),
            (
                "a",
                "One",
                (4.0 * column + 50.0, 40.0),
                "after tile_d",
                "bcdaef xy",
            ),
            // The second row, and the room after its last tile.
            ("a", "One", (left, row + 40.0), "before tile_e", "bcdaef xy"),
            (
                "a",
                "One",
                (column + right, row + 40.0),
                "after tile_f",
                "bcdefa xy",
            ),
            (
                "a",
                "One",
                (2.0 * column + left, row + 40.0),
                "after tile_f",
                "bcdefa xy",
            ),
            (
                "f",
                "One",
                (3.0 * column + right, row + 40.0),
                "",
                "abcdef xy",
            ),
            // Another group.
            (
                "c",
                "Two",
                (column + left, 40.0),
                "before tile_y",
                "abdef xcy",
            ),
            (
                "c",
                "Two",
                (column + right, 40.0),
                "after tile_y",
                "abdef xyc",
            ),
            (
                "c",
                "Two",
                (3.0 * column + left, 40.0),
                "after tile_y",
                "abdef xyc",
            ),
            (
                "y",
                "One",
                (3.0 * column + left, row + 40.0),
                "after tile_f",
                "abcdefy x",
            ),
        ];
        for (source, group, at, mark, expected) in cases {
            let mut m = two_groups();
            let saves = Rc::new(Cell::new(0));
            let count = Rc::clone(&saves);
            m.opened.replace(Some(m.snapshot()));
            m.on_persist = Some(Rc::new(move |_| count.set(count.get() + 1)));
            drag(&mut m, source, group, at);
            assert_eq!(marks(&m).join(", "), mark, "{source} to {group} {at:?}");
            drop_on(&mut m, group);
            assert_eq!(order(&m).join(" "), expected, "{source} to {group} {at:?}");
            assert_eq!(
                saves.get(),
                usize::from(!mark.is_empty()),
                "{source} {at:?}"
            );
            assert!(marks(&m).is_empty(), "the drag is over");
        }
    }

    /// Tiles of two columns, of which a row has two.
    #[test]
    fn a_wide_tile_has_its_halves_too() {
        for (x, expected) in [(100.0, "cab"), (160.0, "acb"), (600.0, "abc")] {
            let mut m = two_groups();
            m.tiles = TileStore::default();
            let ids = ["a", "b", "c"].map(String::from);
            m.tiles.ingest("One", &ids, 2);
            let y = if x > 500.0 { 150.0 } else { 40.0 };
            drag(&mut m, "c", "One", (x, y));
            drop_on(&mut m, "One");
            assert_eq!(order(&m), [expected], "{x}");
        }
    }

    /// What is not shown keeps its place, and is no neighbour.
    #[test]
    fn a_tile_is_beside_those_that_are_shown() {
        let mut m = two_groups();
        // There is no such app now.
        let ids = ["a", "gone", "b", "c"].map(String::from);
        m.tiles.ingest("One", &ids, 1);
        drag(
            &mut m,
            "a",
            "One",
            (f64::from(TILE_PX + TILE_GAP_PX) + 20.0, 40.0),
        );
        assert!(marks(&m).is_empty(), "it is there");
        drop_on(&mut m, "One");
        assert_eq!(order(&m)[0], "agonebc");
        drag(&mut m, "a", "One", (f64::from(3 * TILE_PX), 40.0));
        assert_eq!(marks(&m), ["after tile_c"]);
        drop_on(&mut m, "One");
        assert_eq!(order(&m)[0], "gonebca");
    }

    /// A drag that leaves the tiles, ends, or is of a tile that is gone since, moves none.
    // Mutation checks: leave out `on_drag_leave`; have `TileDragEnded` do nothing, or `open`.
    #[test]
    fn a_drag_that_comes_to_nothing_leaves_no_line() {
        use icedtea_ui::view::EventKind;
        let start = |m: &mut LauncherModel| {
            drag(m, "c", "Two", (20.0, 40.0));
            assert_eq!(marks(m), ["before tile_x"]);
        };
        let mut m = two_groups();
        start(&mut m);
        say(&mut m, "tile_grid_Two", |on| {
            on.fire_unit(EventKind::DragLeave)
        });
        assert!(marks(&m).is_empty(), "it left");
        start(&mut m);
        say(&mut m, "tile_c", |on| {
            on.fire_bool(EventKind::DragEnd, false)
        });
        assert!(marks(&m).is_empty(), "it ended");
        start(&mut m);
        m.tiles.remove("c");
        drop_on(&mut m, "Two");
        assert_eq!(order(&m), ["abdef", "xy"]);
        let mut m = two_groups();
        start(&mut m);
        m.dirs = Vec::new();
        m.scanned = Some(fingerprint(&m.dirs));
        m.open();
        assert!(marks(&m).is_empty(), "the menu closed meanwhile");
    }

    /// Tiles that go during a drag are not told of its end, and have no line when they are back.
    /// What is still said of it moves none.
    // Mutation checks: leave out any one of what ends the drag in `update`, or the one in
    // `keep_selection`; have that end it for whatever comes.
    #[test]
    fn a_drag_ends_with_the_tiles_that_go_meanwhile() {
        let search = |text: &str| LauncherMsg::SearchChanged(text.to_string());
        let drag_c = |m: &mut LauncherModel| {
            drag(m, "c", "Two", (20.0, 40.0));
            assert_eq!(marks(m), ["before tile_x"]);
        };
        let stored = |m: &LauncherModel, ids: &str| {
            let mut now = m.snapshot();
            now.tile_groups[0].ids = ids.chars().map(String::from).collect();
            LauncherMsg::StoreChanged(Arc::new((m.snapshot(), now)))
        };
        let first = two_groups();
        let cases = [
            ("a search", vec![search("zz"), search("")]),
            ("all apps", vec![LauncherMsg::AllAppsToggled]),
            ("back", vec![LauncherMsg::BackToPinned]),
            ("no tile", vec![LauncherMsg::UnpinFromStart("c".into())]),
            ("another store", vec![stored(&first, "abdefc")]),
        ];
        for (case, msgs) in cases {
            let mut m = two_groups();
            drag_c(&mut m);
            for msg in msgs {
                let _ = update(&mut m, msg);
            }
            m.mode = Mode::Pinned;
            assert!(marks(&m).is_empty(), "{case}");
            let before = order(&m);
            let _ = update(
                &mut m,
                LauncherMsg::TileDraggedTo(Some(TilePlace {
                    shown: Arc::from(["x".to_string()]),
                    index: 0,
                    is_after: false,
                })),
            );
            drop_on(&mut m, "Two");
            assert_eq!(order(&m), before, "{case}");
        }
        let mut m = two_groups();
        drag_c(&mut m);
        let same = stored(&m, "abcdef");
        let _ = update(&mut m, same);
        assert_eq!(marks(&m), ["before tile_x"], "no other tiles");
    }

    #[test]
    fn a_settings_result_spawns_the_settings_app() {
        let (mut m, wm) = seeded();
        m.open = true;
        let _ = update(&mut m, LauncherMsg::SearchChanged("displays".into()));
        let cmd = update(&mut m, LauncherMsg::ActivateSelected);
        assert_eq!(
            wm.spawns.borrow().as_slice(),
            ["settings:displays".to_string()],
            "a settings page opens the settings app there"
        );
        assert!(!m.open, "the settings spawn dismisses the menu");
        assert!(quits(&cmd));
    }

    #[test]
    fn a_failed_settings_spawn_reports_a_status_line_and_stays_open() {
        let (mut m, wm) = seeded();
        m.wm = Rc::new(MockWm::failing());
        m.open = true;
        let cmd = update(
            &mut m,
            LauncherMsg::ActivateResult {
                kind: ProviderKind::Settings,
                id: "displays".into(),
            },
        );
        assert!(
            wm.spawns.borrow().is_empty(),
            "no spawn reached a live wm on the failing path"
        );
        assert!(m.open, "a failed settings spawn keeps the menu open");
        assert!(!quits(&cmd));
        let status = m.status.clone().expect("a status line");
        assert!(status.contains("Settings"), "names Settings: {status}");
        assert!(by_id(&view(&m), "launcher_status").is_some());
    }

    #[test]
    fn a_file_result_opens_through_the_injected_opener() {
        use std::sync::atomic::{AtomicU64, Ordering};

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "icedtea-launcher-file-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        std::fs::write(dir.join("report.txt"), b"x").expect("fixture");

        let (mut m, _) = seeded();
        m.files = Some(FilesProvider::scan(std::slice::from_ref(&dir), 10).into());
        m.open = true;
        let opened: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let sink = opened.clone();
        m.file_open = Rc::new(move |path| {
            sink.borrow_mut().push(path.to_string());
            Ok(())
        });
        let _ = update(&mut m, LauncherMsg::SearchChanged("report".into()));
        let cmd = update(&mut m, LauncherMsg::ActivateSelected);
        assert!(
            opened.borrow()[0].ends_with("report.txt"),
            "the file path reaches the opener: {:?}",
            opened.borrow()
        );
        assert!(!m.open, "opening a file dismisses the menu");
        assert!(quits(&cmd));
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn a_failed_file_open_reports_a_status_line_and_stays_open() {
        let (mut m, _) = seeded();
        m.open = true;
        m.file_open = Rc::new(|_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "no registered handler",
            ))
        });
        let cmd = update(
            &mut m,
            LauncherMsg::ActivateResult {
                kind: ProviderKind::File,
                id: "/tmp/report.txt".into(),
            },
        );
        assert!(m.open, "a failed open keeps the menu open");
        assert!(!quits(&cmd));
        let status = m.status.clone().expect("a status line");
        assert!(
            status.contains("Could not open"),
            "the failure surfaces: {status}"
        );
        assert!(by_id(&view(&m), "launcher_status").is_some());
    }

    #[test]
    fn all_apps_toggles_mode_and_back_returns_to_pinned() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        let _ = update(&mut m, LauncherMsg::SearchChanged("fire".into()));
        assert_eq!(m.query, "fire");
        let _ = update(&mut m, LauncherMsg::AllAppsToggled);
        assert_eq!(m.mode(), Mode::AllApps);
        assert!(
            m.query.is_empty(),
            "All apps resets the search query so the A-Z list is self-consistent"
        );
        assert!(m.selected.is_none(), "no stale results selection survives");
        let _ = update(&mut m, LauncherMsg::BackToPinned);
        assert_eq!(m.mode(), Mode::Pinned);
    }

    #[test]
    fn the_all_apps_toggle_appears_only_in_pinned_and_back_only_in_all_apps() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        m.index = DesktopIndex::from_entries(vec![entry("a", "Alpha")]);
        let pinned = view(&m);
        assert!(
            by_id(&pinned, "launcher_all_toggle").is_some(),
            "Pinned offers the toggle"
        );
        assert!(
            by_id(&pinned, "launcher_back").is_none(),
            "Pinned offers no back control"
        );
        let header = by_id(&pinned, "launcher_pinned_header").expect("#launcher_pinned_header");
        assert!(
            by_id(header, "launcher_all_toggle").is_some(),
            "the toggle sits under #launcher_pinned_header"
        );
        m.mode = Mode::AllApps;
        let all_apps = view(&m);
        assert!(
            by_id(&all_apps, "launcher_back").is_some(),
            "All apps offers the back control"
        );
        assert!(by_id(&all_apps, "launcher_all_toggle").is_none());
        // Spec §2: the toggle is not offered in the search `Results` view.
        let _ = update(&mut m, LauncherMsg::SearchChanged("al".into()));
        assert_eq!(m.mode(), Mode::Results);
        assert!(by_id(&view(&m), "launcher_all_toggle").is_none());
    }

    #[test]
    fn the_letter_jump_lives_on_the_az_list_not_the_pinned_all_list() {
        use icedtea_ui::view::EventKind;
        use icedtea_ui::window::keyboard::Mods;

        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        m.index = DesktopIndex::from_entries(vec![entry("m", "Music")]);
        let event = KeyEvent {
            keycode: 0,
            keysym: xkb::Keysym::from(xkb::keysyms::KEY_m),
            base: xkb::Keysym::from(xkb::keysyms::KEY_m),
            utf8: Some("m".to_string()),
            mods: Mods::empty(),
            consumed: Mods::empty(),
            pressed: true,
            repeat: false,
            serial: 0,
            time_ms: 0,
        };
        // The A–Z list carries the jump (spec §2: it moved into the A–Z list).
        m.mode = Mode::AllApps;
        let all_apps = view(&m);
        let msg = by_id(&all_apps, "launcher")
            .expect("#launcher")
            .handlers
            .fire_key(EventKind::KeyPressed, &event)
            .expect("the A–Z list carries the letter jump");
        assert!(matches!(msg, LauncherMsg::LetterJump('m')));
        // Enter carries text as well, and has its own meaning at the root.
        let enter = KeyEvent {
            utf8: Some("\r".to_string()),
            ..event.clone()
        };
        assert!(
            by_id(&all_apps, "launcher")
                .expect("#launcher")
                .handlers
                .fire_key(EventKind::KeyPressed, &enter)
                .is_none()
        );
        // The pinned view's All list no longer does.
        let _ = update(&mut m, LauncherMsg::BackToPinned);
        let pinned = view(&m);
        assert!(
            by_id(&pinned, "launcher_all")
                .expect("#launcher_all")
                .handlers
                .fire_key(EventKind::KeyPressed, &event)
                .is_none(),
            "the jump moved out of the pinned All list"
        );
    }

    #[test]
    fn sections_render_only_on_an_empty_query() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        m.index = DesktopIndex::from_entries(vec![entry("a", "Alpha")]);
        m.recency.record("a");
        assert!(by_id(&view(&m), "launcher_section_Recent").is_some());
        // A section row is not a top hit: it never carries `.suggested-action`.
        assert!(
            !classes(&view(&m), "section_recent_a").contains(&"suggested-action".to_string()),
            "section rows do not inherit the top-hit class"
        );
        // The reachable path: typing sets the query and enters `Results`, so
        // the sections disappear.
        let _ = update(&mut m, LauncherMsg::SearchChanged("al".into()));
        assert_eq!(m.mode(), Mode::Results, "typing enters Results");
        assert!(by_id(&view(&m), "launcher_section_Recent").is_none());
        // The query is the gate, not the mode: a directly-set query on Pinned
        // is equally section-free.
        m.mode = Mode::Pinned;
        m.query = "al".into();
        assert!(by_id(&view(&m), "launcher_section_Recent").is_none());
        // Clearing the query returns to Pinned with the sections back.
        let _ = update(&mut m, LauncherMsg::SearchChanged(String::new()));
        assert_eq!(m.mode(), Mode::Pinned, "clearing the query leaves Results");
        assert!(by_id(&view(&m), "launcher_section_Recent").is_some());
    }

    #[test]
    fn every_node_id_is_unique_on_the_empty_query_view() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        m.index = DesktopIndex::from_entries(vec![
            entry("a", "Alpha"),
            entry("b", "Beta"),
            entry("c", "Gamma"),
        ]);
        // Recency puts every app in both sections; the pin and tile put them
        // in the other panes too, so every render site collides if the ids
        // are not namespaced per pane/section.
        for id in ["a", "b", "c"] {
            m.recency.record(id);
        }
        m.pins.pin("a");
        m.tiles.ingest("Web", &["a".to_string()], 1);
        let v = view(&m);
        let mut ids: Vec<&str> = Vec::new();
        collect_ids(&v, &mut ids);
        let mut seen = std::collections::HashSet::new();
        let duplicates: Vec<&str> = ids.iter().copied().filter(|id| !seen.insert(*id)).collect();
        assert!(
            duplicates.is_empty(),
            "node ids repeat on the empty-query view: {duplicates:?}"
        );
    }

    #[test]
    fn the_app_menu_lists_exactly_the_supported_actions() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        m.index = DesktopIndex::from_entries(vec![entry("a", "Alpha")]);
        m.menu = Some(ContextMenu {
            target: MenuTarget::App { id: "a".into() },
            anchor: (0.0, 0.0),
        });
        let v = context_menu_view(&m);
        for id in [
            "menu_open",
            "menu_pin_start",
            "menu_pin_taskbar",
            "menu_file_location",
        ] {
            assert!(has_id(&v, id), "the app menu must offer #{id}");
        }
        assert!(
            !has_id(&v, "menu_resize"),
            "no Resize: TileGroup sizes whole groups"
        );
    }

    #[test]
    fn the_tile_menu_offers_unpin_only() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        m.menu = Some(ContextMenu {
            target: MenuTarget::Tile { id: "a".into() },
            anchor: (0.0, 0.0),
        });
        let v = context_menu_view(&m);
        assert!(has_id(&v, "menu_unpin"));
        assert!(!has_id(&v, "menu_open"));
    }

    #[test]
    fn a_menu_action_folds_its_message_and_closes_the_menu() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        m.menu = Some(ContextMenu {
            target: MenuTarget::App { id: "a".into() },
            anchor: (0.0, 0.0),
        });
        let _ = update(&mut m, LauncherMsg::PinToTaskbar("a".into()));
        assert!(m.taskbar_pins().is_pinned("a"));
        assert!(m.menu().is_none(), "an action closes the menu");
    }

    /// Critical fix: the taskbar row's label and its message must agree. When
    /// the label reads "Unpin from taskbar" the click must fold
    /// `UnpinFromTaskbar`, never `PinToTaskbar` (which would re-pin).
    #[test]
    fn the_taskbar_menu_item_unpins_when_pinned() {
        use icedtea_ui::view::EventKind;

        let (mut m, _) = seeded();
        m.taskbar_pins.pin("firefox");
        m.menu = Some(ContextMenu {
            target: MenuTarget::App {
                id: "firefox".into(),
            },
            anchor: (0.0, 0.0),
        });
        let click = |m: &LauncherModel, id: &str| {
            by_id(&context_menu_view(m), id)
                .unwrap_or_else(|| panic!("#{id}"))
                .handlers
                .fire_unit(EventKind::Click)
                .expect("a click handler")
        };
        assert!(matches!(
            click(&m, "menu_pin_taskbar"),
            LauncherMsg::UnpinFromTaskbar(ref id) if id == "firefox"
        ));
        let msg = click(&m, "menu_pin_taskbar");
        let _ = update(&mut m, msg);
        assert!(
            !m.taskbar_pins().is_pinned("firefox"),
            "the 'Unpin from taskbar' item must unpin, not re-pin"
        );
        // Unpinned again: the same item now pins.
        m.menu = Some(ContextMenu {
            target: MenuTarget::App {
                id: "firefox".into(),
            },
            anchor: (0.0, 0.0),
        });
        assert!(matches!(
            click(&m, "menu_pin_taskbar"),
            LauncherMsg::PinToTaskbar(ref id) if id == "firefox"
        ));
        let msg = click(&m, "menu_pin_taskbar");
        let _ = update(&mut m, msg);
        assert!(m.taskbar_pins().is_pinned("firefox"));
    }

    /// Important fix: a tile need not be pinned to Start, so the tile menu's
    /// "Unpin from Start" must be an unconditional unpin, not a toggle
    /// (which would *pin* a tiled-but-unpinned app).
    #[test]
    fn the_tile_menu_unpins_without_pinning() {
        use icedtea_ui::view::EventKind;

        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        m.index = DesktopIndex::from_entries(vec![entry("a", "Alpha")]);
        m.tiles.ingest("Web", &["a".to_string()], 1);
        assert!(!m.pins.is_pinned("a"), "a tile need not be pinned to Start");
        m.menu = Some(ContextMenu {
            target: MenuTarget::Tile { id: "a".into() },
            anchor: (0.0, 0.0),
        });
        let msg = by_id(&context_menu_view(&m), "menu_unpin")
            .expect("#menu_unpin")
            .handlers
            .fire_unit(EventKind::Click)
            .expect("a click handler");
        assert!(matches!(msg, LauncherMsg::UnpinFromStart(ref id) if id == "a"));
        let _ = update(&mut m, msg);
        assert!(
            !m.pins.is_pinned("a"),
            "Unpin from Start on a tile must never pin"
        );
    }

    /// Critical fix: the click point the handler reports is node-local, while
    /// the positioner's anchor is window space. Lifting a local point by the
    /// row's window-frame origin is what the anchor fix does.
    #[test]
    fn the_menu_anchor_lifts_the_local_click_point_into_window_space() {
        let row = Rect {
            x: 100.0,
            y: 400.0,
            width: 200.0,
            height: 40.0,
        };
        assert_eq!(
            menu_anchor_point(row, (4.0, 7.0)),
            (104.0, 407.0),
            "local (4, 7) in a row at window (100, 400) is window (104, 407)"
        );
    }

    /// Minor fix: reopening the menu over a live popup closes the old surface
    /// first, so `Window::open_popup` cannot orphan it.
    #[test]
    fn reopening_the_menu_closes_the_previous_popup() {
        let (mut m, _) = seeded();
        let first = PopupKey::from_raw(1);
        let _ = update(
            &mut m,
            LauncherMsg::ContextMenuOpened {
                target: MenuTarget::App { id: "a".into() },
                at: (0.0, 0.0),
                node: "app_a".into(),
            },
        );
        let _ = update(&mut m, LauncherMsg::MenuAnchorReady);
        let _ = update(&mut m, LauncherMsg::MenuPopupOpened(first));
        let cmd = update(
            &mut m,
            LauncherMsg::ContextMenuOpened {
                target: MenuTarget::App { id: "b".into() },
                at: (1.0, 1.0),
                node: "app_b".into(),
            },
        );
        let flat = cmd.flatten();
        assert!(
            flat.iter()
                .any(|c| matches!(c, Cmd::ClosePopup(k) if *k == first)),
            "the previous popup must be closed: {flat:?}"
        );
        // The new popup opens from the anchor-ready fold, not the request.
        let open = update(&mut m, LauncherMsg::MenuAnchorReady).flatten();
        assert!(
            open.iter().any(|c| matches!(c, Cmd::OpenPopup { .. })),
            "the new popup must still open: {open:?}"
        );
    }

    /// Finding (a): the frame hook does no work with no menu pending or open,
    /// and on demand publishes exactly the one clicked node.
    #[test]
    fn the_frame_hook_short_circuits_when_no_menu_is_open() {
        let row_box = Rect {
            x: 30.0,
            y: 300.0,
            width: 200.0,
            height: 40.0,
        };
        let lookup = |id: &str| (id == "app_music").then_some(row_box);
        // Gate closed: no publication at all, even with a pending node.
        assert!(
            pending_menu_boxes(false, Some("app_music"), lookup).is_none(),
            "no menu open means no per-row work"
        );
        // Gate open but nothing pending (the menu is anchored): no work.
        assert!(
            pending_menu_boxes(true, None, lookup).is_none(),
            "an already-anchored menu does no per-frame work"
        );
        // Gate open and pending: exactly the one node's window-frame box.
        let published = pending_menu_boxes(true, Some("app_music"), lookup)
            .expect("a pending menu publishes its node");
        assert_eq!(published.len(), 1, "one lookup, one entry");
        assert_eq!(published.get("app_music"), Some(&row_box));
        // A node the toolkit has not laid out publishes an empty map (the
        // caller logs and falls back to the local point).
        assert_eq!(
            pending_menu_boxes(true, Some("app_music"), |_| None),
            Some(HashMap::new())
        );
    }

    /// Minor fix: a full close drops the tracked popup key, for symmetry with
    /// `close_menu`.
    #[test]
    fn close_clears_the_tracked_menu_key() {
        let (mut m, _) = seeded();
        let _ = update(
            &mut m,
            LauncherMsg::ContextMenuOpened {
                target: MenuTarget::App { id: "a".into() },
                at: (0.0, 0.0),
                node: "app_a".into(),
            },
        );
        let _ = update(&mut m, LauncherMsg::MenuPopupOpened(PopupKey::from_raw(2)));
        let _ = update(&mut m, LauncherMsg::Close);
        assert!(m.menu_key.is_none(), "close must drop the popup key");
    }

    /// The menu labels follow the two pin stores, so the row reads
    /// "Unpin …" once pinned and "Pin …" once unpinned.
    #[test]
    fn the_app_menu_labels_follow_the_pin_stores() {
        let (mut m, _) = seeded();
        m.menu = Some(ContextMenu {
            target: MenuTarget::App {
                id: "firefox".into(),
            },
            anchor: (0.0, 0.0),
        });
        let label = |v: &View<LauncherMsg>, id: &str| {
            // The name leads and a filler takes the rest, as in the power menu.
            let [content] = by_id(v, id)?.children.as_slice() else {
                panic!("#{id} has one content row");
            };
            let [name, filler] = content.children.as_slice() else {
                panic!("#{id} is a name from the left");
            };
            assert!(filler.props.bool(PropName::Hexpand, false), "#{id}");
            name.props.str(PropName::Label).map(str::to_string)
        };
        // firefox is pinned to Start but not to the taskbar in `seeded`.
        let v = context_menu_view(&m);
        assert_eq!(
            label(&v, "menu_pin_start").as_deref(),
            Some("Unpin from Start")
        );
        assert_eq!(
            label(&v, "menu_pin_taskbar").as_deref(),
            Some("Pin to taskbar")
        );
        // An app the bar could not launch can only be taken off it.
        m.index = DesktopIndex::from_entries(vec![DesktopEntry {
            try_exec: Some("icedtea-no-such-binary".into()),
            ..entry("firefox", "Firefox")
        }]);
        assert!(by_id(&context_menu_view(&m), "menu_pin_taskbar").is_none());
        m.index = DesktopIndex::from_entries(vec![entry("firefox", "Firefox")]);
        let v = context_menu_view(&m);
        assert_eq!(
            label(&v, "menu_pin_taskbar").as_deref(),
            Some("Pin to taskbar")
        );
        m.taskbar_pins.pin("firefox");
        let v = context_menu_view(&m);
        assert_eq!(
            label(&v, "menu_pin_taskbar").as_deref(),
            Some("Unpin from taskbar")
        );
        m.pins.unpin("firefox");
        let v = context_menu_view(&m);
        assert_eq!(label(&v, "menu_pin_start").as_deref(), Some("Pin to Start"));
    }

    /// Right-click opens the menu at the release point for both targets;
    /// left-click still launches and other buttons stay inert.
    #[test]
    fn right_click_opens_the_menu_at_the_click_point_and_left_click_launches() {
        use icedtea_ui::view::EventKind;
        use icedtea_ui::window::pointer::{BTN_LEFT, BTN_MIDDLE, BTN_RIGHT};

        let (mut m, wm) = seeded();
        let v = view(&m);
        let msg = by_id(&v, "app_music")
            .expect("music row")
            .handlers
            .fire_pair_button(EventKind::PointerUp, 4.0, 7.0, BTN_RIGHT)
            .expect("a pointer-up handler");
        assert!(
            matches!(
                msg,
                LauncherMsg::ContextMenuOpened {
                    target: MenuTarget::App { ref id },
                    at: (4.0, 7.0),
                    ref node,
                } if id == "music" && node == "app_music"
            ),
            "right-click on a row opens its app menu with the row's own node id"
        );
        let tile_view = view(&m);
        let msg = by_id(&tile_view, "tile_firefox")
            .expect("firefox tile")
            .handlers
            .fire_pair_button(EventKind::PointerUp, 1.0, 2.0, BTN_RIGHT)
            .expect("a pointer-up handler");
        assert!(
            matches!(
                msg,
                LauncherMsg::ContextMenuOpened {
                    target: MenuTarget::Tile { ref id },
                    at: (1.0, 2.0),
                    ref node,
                } if id == "firefox" && node == "tile_firefox"
            ),
            "right-click on a tile opens its tile menu"
        );
        // Left release launches.
        m.open = true;
        let v = view(&m);
        let msg = by_id(&v, "app_music")
            .expect("music row")
            .handlers
            .fire_pair_button(EventKind::PointerUp, 4.0, 4.0, BTN_LEFT)
            .expect("a pointer-up handler");
        assert!(matches!(
            msg,
            LauncherMsg::ActivateResult {
                kind: ProviderKind::App,
                ..
            }
        ));
        let _ = update(&mut m, msg);
        assert_eq!(wm.spawns.borrow().as_slice(), ["music".to_string()]);
        // The launch above dismissed the menu; reopen for the inert-button
        // probe below.
        m.open = true;
        let v = view(&m);
        let msg = by_id(&v, "app_files")
            .expect("files row")
            .handlers
            .fire_pair_button(EventKind::PointerUp, 4.0, 4.0, BTN_MIDDLE)
            .expect("a pointer-up handler");
        assert!(matches!(msg, LauncherMsg::Ignore));
        let cmd = update(&mut m, msg);
        assert!(matches!(cmd, Cmd::None));
        assert_eq!(wm.spawns.borrow().len(), 1);
        assert!(m.open);
    }

    /// Opening the menu is two folds: `ContextMenuOpened` records the pending
    /// anchor, then the frame hook's `MenuAnchorReady` opens the popup. With
    /// no published border box for the node (the unit-test case), the anchor
    /// falls back to the raw click point; the window-frame lift is covered by
    /// `the_menu_anchor_lifts_the_local_click_point_into_window_space` and the
    /// integration gate.
    #[test]
    fn opening_the_menu_emits_a_popup_at_the_click_point() {
        let (mut m, _) = seeded();
        let opened = update(
            &mut m,
            LauncherMsg::ContextMenuOpened {
                target: MenuTarget::App { id: "music".into() },
                at: (12.0, 34.0),
                node: "app_music".into(),
            },
        );
        assert!(
            matches!(opened, Cmd::None),
            "the popup waits for the frame hook to publish the anchor"
        );
        let cmd = update(&mut m, LauncherMsg::MenuAnchorReady);
        let Cmd::OpenPopup {
            anchor,
            positioner,
            view: body_fn,
        } = cmd
        else {
            panic!("the menu opens a popup");
        };
        let PopupAnchorPoint::Rect(rect) = anchor else {
            panic!("the anchor is the click point as a rect");
        };
        assert_eq!(
            (rect.x, rect.y, rect.width, rect.height),
            (12.0, 34.0, 1.0, 1.0)
        );
        assert_eq!(positioner.size, (MENU_WIDTH, menu_height(4)));
        assert_eq!(positioner.anchor_rect, rect);
        let body = body_fn();
        for id in [
            "launcher_menu",
            "menu_open",
            "menu_pin_start",
            "menu_pin_taskbar",
            "menu_file_location",
        ] {
            assert!(has_id(&body, id), "the popup body offers #{id}");
        }
        // The body is a snapshot: dismissing the model's menu does not
        // change what the already-open popup renders.
        let _ = update(&mut m, LauncherMsg::ContextMenuDismissed);
        assert!(
            has_id(&body_fn(), "menu_open"),
            "the snapshot outlives the model's menu"
        );
    }

    /// Escape with a menu open folds `ContextMenuDismissed`; with none it
    /// keeps the existing close-the-launcher behaviour.
    ///
    /// The open-menu half fires the **popup's** key map, not the launcher
    /// root's: an open popup holds the seat's keyboard grab, so its tree is
    /// what keys route to (`ui/src/view/app.rs`'s `route`), and the launcher
    /// root's handler never sees them. Deleting `menu_body`'s `.on_key` makes
    /// the first `fire_key` return `None` and this test fail.
    #[test]
    fn escape_dismisses_an_open_menu_before_the_launcher() {
        use icedtea_ui::view::EventKind;
        use icedtea_ui::window::keyboard::Mods;

        let event = KeyEvent {
            keycode: 0,
            keysym: xkb::Keysym::Escape,
            base: xkb::Keysym::Escape,
            utf8: None,
            mods: Mods::empty(),
            consumed: Mods::empty(),
            pressed: true,
            repeat: false,
            serial: 0,
            time_ms: 0,
        };
        let (mut m, _) = seeded();
        m.menu = Some(ContextMenu {
            target: MenuTarget::App { id: "a".into() },
            anchor: (0.0, 0.0),
        });
        // The popup's own root key map owns Escape while the menu is open.
        let popup = context_menu_view(&m);
        let msg = by_id(&popup, "launcher_menu")
            .expect("the popup root")
            .handlers
            .fire_key(EventKind::KeyPressed, &event)
            .expect("the popup's key map");
        assert!(matches!(msg, LauncherMsg::ContextMenuDismissed));
        // With no menu open, the launcher root still maps Escape to Close.
        m.menu = None;
        let closed = view(&m);
        let msg = by_id(&closed, "launcher")
            .expect("the panel")
            .handlers
            .fire_key(EventKind::KeyPressed, &event)
            .expect("the root key map");
        assert!(matches!(msg, LauncherMsg::Close));
    }

    /// The live popup's key is what an action (and Escape) closes; a
    /// compositor dismissal only clears the matching key.
    #[test]
    fn an_action_closes_the_live_popup_surface_by_its_key() {
        let (mut m, _) = seeded();
        let key = PopupKey::from_raw(7);
        let _ = update(
            &mut m,
            LauncherMsg::ContextMenuOpened {
                target: MenuTarget::App { id: "music".into() },
                at: (1.0, 2.0),
                node: "app_music".into(),
            },
        );
        let _ = update(&mut m, LauncherMsg::MenuAnchorReady);
        let _ = update(&mut m, LauncherMsg::MenuPopupOpened(key));
        let cmd = update(&mut m, LauncherMsg::PinToTaskbar("music".into()));
        assert!(
            matches!(cmd, Cmd::ClosePopup(k) if k == key),
            "the action closes the live popup: {cmd:?}"
        );
        assert!(m.menu.is_none());
        assert!(m.menu_key.is_none());
        assert!(m.taskbar_pins().is_pinned("music"));
    }

    #[test]
    fn escape_closes_the_live_popup_surface_by_its_key() {
        let (mut m, _) = seeded();
        let key = PopupKey::from_raw(4);
        let _ = update(
            &mut m,
            LauncherMsg::ContextMenuOpened {
                target: MenuTarget::App { id: "a".into() },
                at: (0.0, 0.0),
                node: "app_a".into(),
            },
        );
        let _ = update(&mut m, LauncherMsg::MenuAnchorReady);
        let _ = update(&mut m, LauncherMsg::MenuPopupOpened(key));
        let cmd = update(&mut m, LauncherMsg::ContextMenuDismissed);
        assert!(matches!(cmd, Cmd::ClosePopup(k) if k == key));
        assert!(m.menu.is_none());
    }

    /// Also one whose popup has yet to be asked for, or is on its way.
    // Mutation check: close none.
    #[test]
    fn the_context_menu_closes_as_the_surface_changes() {
        let key = PopupKey::from_raw(4);
        for steps in 1..=3 {
            let (mut m, _) = seeded();
            let cmd = update(&mut m, LauncherMsg::SurfaceChanged);
            assert!(matches!(cmd, Cmd::None));
            let mut opening = vec![
                LauncherMsg::ContextMenuOpened {
                    target: MenuTarget::App { id: "a".into() },
                    at: (0.0, 0.0),
                    node: "app_a".into(),
                },
                LauncherMsg::MenuAnchorReady,
                LauncherMsg::MenuPopupOpened(key),
            ];
            let late = opening.split_off(steps);
            for msg in opening {
                let _ = update(&mut m, msg);
            }
            let cmd = update(&mut m, LauncherMsg::SurfaceChanged);
            let is_closed = matches!(cmd, Cmd::ClosePopup(k) if k == key);
            assert_eq!(is_closed, steps == 3, "{steps}: {cmd:?}");
            assert!(m.menu.is_none() && m.menu_key.is_none(), "{steps}");
            for msg in late {
                let has_opened = matches!(msg, LauncherMsg::MenuPopupOpened(_));
                let cmd = update(&mut m, msg);
                assert!(!matches!(cmd, Cmd::OpenPopup { .. }), "{steps}");
                assert_eq!(matches!(cmd, Cmd::ClosePopup(_)), has_opened, "{steps}");
            }
        }
    }

    #[test]
    fn the_popup_lifecycle_maps_onto_the_menu_messages() {
        let key = PopupKey::from_raw(5);
        assert!(matches!(
            menu_popup_message(PopupEvent::Opened(key)),
            Some(LauncherMsg::MenuPopupOpened(k)) if k == key
        ));
        assert!(matches!(
            menu_popup_message(PopupEvent::Dismissed(key)),
            Some(LauncherMsg::MenuPopupDismissed(k)) if k == key
        ));
    }

    #[test]
    fn a_compositor_dismissal_only_clears_the_matching_menu_key() {
        let (mut m, _) = seeded();
        let key = PopupKey::from_raw(3);
        let _ = update(
            &mut m,
            LauncherMsg::ContextMenuOpened {
                target: MenuTarget::App { id: "a".into() },
                at: (0.0, 0.0),
                node: "app_a".into(),
            },
        );
        let _ = update(&mut m, LauncherMsg::MenuAnchorReady);
        let _ = update(&mut m, LauncherMsg::MenuPopupOpened(key));
        // A stale dismissal for a replaced popup must not close the live one.
        let _ = update(
            &mut m,
            LauncherMsg::MenuPopupDismissed(PopupKey::from_raw(9)),
        );
        assert!(m.menu.is_some());
        let _ = update(&mut m, LauncherMsg::MenuPopupDismissed(key));
        assert!(m.menu.is_none());
        assert!(m.menu_key.is_none());
    }

    #[test]
    fn a_context_menu_opens_on_its_target_and_dismisses() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        let _ = update(
            &mut m,
            LauncherMsg::ContextMenuOpened {
                target: MenuTarget::App {
                    id: "firefox".into(),
                },
                at: (10.0, 20.0),
                node: "app_firefox".into(),
            },
        );
        assert_eq!(
            m.menu().map(|menu| &menu.target),
            Some(&MenuTarget::App {
                id: "firefox".into()
            })
        );
        let _ = update(&mut m, LauncherMsg::ContextMenuDismissed);
        assert!(m.menu().is_none());
    }

    #[test]
    fn pin_to_taskbar_toggles_the_store_both_ways() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        let _ = update(&mut m, LauncherMsg::PinToTaskbar("firefox".into()));
        assert!(m.taskbar_pins().is_pinned("firefox"));
        let _ = update(&mut m, LauncherMsg::UnpinFromTaskbar("firefox".into()));
        assert!(!m.taskbar_pins().is_pinned("firefox"));
    }

    #[test]
    fn taskbar_pins_are_idempotent_and_keep_insertion_order() {
        let mut pins = TaskbarPins::default();
        pins.pin("firefox");
        pins.pin("firefox");
        pins.pin("music");
        pins.pin("files");
        assert_eq!(
            pins.ids().to_vec(),
            ["firefox", "music", "files"].map(String::from),
            "one entry per id, in pin order"
        );
        pins.unpin("music");
        assert_eq!(
            pins.ids().to_vec(),
            ["firefox", "files"].map(String::from),
            "unpin removes only the named id and preserves order"
        );
        pins.unpin("ghost");
        assert_eq!(
            pins.ids().to_vec(),
            ["firefox", "files"].map(String::from),
            "an unknown id is a no-op"
        );
    }

    #[test]
    fn open_file_location_opens_the_desktop_directory_through_the_seam() {
        let dir = std::env::temp_dir().join(format!(
            "icedtea-launcher-locate-{}-{}",
            std::process::id(),
            "found"
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        std::fs::write(
            dir.join("firefox.desktop"),
            "[Desktop Entry]\nName=Firefox\nExec=firefox\n",
        )
        .expect("fixture");
        let (mut m, _) = seeded();
        m.dirs = vec![dir.clone()];
        m.open = true;
        let opened: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let sink = opened.clone();
        m.file_open = Rc::new(move |path| {
            sink.borrow_mut().push(path.to_string());
            Ok(())
        });
        let cmd = update(&mut m, LauncherMsg::OpenFileLocation("firefox".into()));
        assert_eq!(
            opened.borrow().as_slice(),
            [dir.to_string_lossy().into_owned()],
            "the .desktop's directory reaches the opener"
        );
        assert!(
            m.status.is_none(),
            "a successful locate leaves no status: {:?}",
            m.status
        );
        assert!(m.menu.is_none(), "opening the location dismisses the menu");
        assert!(quits(&cmd), "the launcher makes way for the file manager");
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn open_file_location_unknown_id_is_a_status_line_and_never_opens() {
        let (mut m, _) = seeded();
        m.dirs = vec![std::path::PathBuf::from("/nonexistent-icedtea-locate")];
        let opened: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let sink = opened.clone();
        m.file_open = Rc::new(move |path| {
            sink.borrow_mut().push(path.to_string());
            Ok(())
        });
        let cmd = update(&mut m, LauncherMsg::OpenFileLocation("ghost-app".into()));
        assert!(
            opened.borrow().is_empty(),
            "an unknown id never reaches the opener"
        );
        let status = m.status.clone().expect("a status line");
        assert!(status.contains("ghost-app"), "names the id: {status}");
        assert!(!quits(&cmd));
    }

    #[test]
    fn open_file_location_failure_reports_a_status_line() {
        let dir = std::env::temp_dir().join(format!(
            "icedtea-launcher-locate-{}-{}",
            std::process::id(),
            "fail"
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        std::fs::write(
            dir.join("firefox.desktop"),
            "[Desktop Entry]\nName=Firefox\nExec=firefox\n",
        )
        .expect("fixture");
        let (mut m, _) = seeded();
        m.dirs = vec![dir.clone()];
        m.open = true;
        m.file_open = Rc::new(|_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "no registered handler",
            ))
        });
        let _ = update(&mut m, LauncherMsg::OpenFileLocation("firefox".into()));
        let status = m.status.clone().expect("a status line");
        assert!(
            status.contains("Could not open"),
            "the failure surfaces: {status}"
        );
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn a_taskbar_action_or_close_clears_the_open_menu() {
        let (mut m, _) = seeded();
        m.open = true;
        let open_menu = |m: &mut LauncherModel| {
            let _ = update(
                m,
                LauncherMsg::ContextMenuOpened {
                    target: MenuTarget::Tile {
                        id: "firefox".into(),
                    },
                    at: (3.0, 4.0),
                    node: "tile_firefox".into(),
                },
            );
            assert!(m.menu.is_some());
        };
        open_menu(&mut m);
        let _ = update(&mut m, LauncherMsg::PinToTaskbar("firefox".into()));
        assert!(m.menu.is_none(), "pin dismisses the menu");
        open_menu(&mut m);
        let _ = update(&mut m, LauncherMsg::UnpinFromTaskbar("firefox".into()));
        assert!(m.menu.is_none(), "unpin dismisses the menu");
        open_menu(&mut m);
        let _ = update(&mut m, LauncherMsg::Close);
        assert!(m.menu.is_none(), "close clears the menu");
    }

    #[test]
    fn pin_from_the_context_menu_clears_it_and_takes_effect() {
        let (mut m, _) = seeded();
        m.open = true;
        let _ = update(
            &mut m,
            LauncherMsg::ContextMenuOpened {
                target: MenuTarget::App { id: "music".into() },
                at: (5.0, 6.0),
                node: "app_music".into(),
            },
        );
        assert!(m.menu.is_some());
        let _ = update(&mut m, LauncherMsg::SetPinned("music".into(), true));
        assert!(
            m.menu.is_none(),
            "the menu's Pin to Start / Unpin from Start closes it"
        );
        assert!(m.pins.is_pinned("music"), "the pin took effect");
        let _ = update(&mut m, LauncherMsg::SetPinned("music".into(), false));
        assert!(!m.pins.is_pinned("music"), "the unpin took effect");
    }

    #[test]
    fn open_file_location_opens_the_copy_the_menu_shows() {
        let base = std::env::temp_dir().join(format!(
            "icedtea-launcher-locate-shadow-{}",
            std::process::id()
        ));
        let user = base.join("user");
        let system = base.join("system");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&user).expect("user dir");
        std::fs::create_dir_all(&system).expect("system dir");
        std::fs::write(
            user.join("browser.desktop"),
            "[Desktop Entry]\nName=Browser (user)\n",
        )
        .expect("user fixture");
        std::fs::write(
            system.join("browser.desktop"),
            "[Desktop Entry]\nName=Browser\nExec=browser\n",
        )
        .expect("system fixture");
        let (mut m, _) = seeded();
        m.dirs = vec![user.clone(), system.clone()];
        m.open = true;
        let opened: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let sink = opened.clone();
        m.file_open = Rc::new(move |path| {
            sink.borrow_mut().push(path.to_string());
            Ok(())
        });
        // The user's copy names no program, so the menu has the system's.
        assert!(
            DesktopIndex::scan(&m.dirs)
                .iter()
                .any(|e| e.id == "browser")
        );
        let _ = update(&mut m, LauncherMsg::OpenFileLocation("browser".into()));
        assert_eq!(
            opened.borrow().as_slice(),
            [system.to_string_lossy().into_owned()],
            "the system copy's directory opens"
        );
        // One that hides the app is not passed over.
        std::fs::write(
            user.join("browser.desktop"),
            "[Desktop Entry]\nName=Browser (user)\nExec=browser\nNoDisplay=true\n",
        )
        .expect("user fixture");
        let _ = update(&mut m, LauncherMsg::OpenFileLocation("browser".into()));
        assert_eq!(opened.borrow().len(), 1);
        assert!(m.status.is_some(), "no such app in the menu");
        std::fs::remove_dir_all(&base).expect("cleanup");
    }

    #[test]
    fn opening_rescans_only_when_the_app_dirs_changed() {
        // The spec's gated rescan: steady-state opens read no file.
        let dir = std::env::temp_dir().join(format!("icedtea-launcher-fp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        std::fs::write(
            dir.join("a.desktop"),
            "[Desktop Entry]\nName=App A\nExec=a\n",
        )
        .expect("fixture");
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        m.dirs = vec![dir.clone()];
        m.open();
        assert!(m.open);
        assert_eq!(m.index.apps().len(), 1);
        let first = fingerprint(&m.dirs);
        // Steady state: the fingerprint is stable, so the next open reuses
        // the index it already holds.
        assert_eq!(fingerprint(&m.dirs), first);
        m.open();
        assert_eq!(m.index.apps().len(), 1);
        // A new file moves the fingerprint and the next open picks it up.
        std::fs::write(
            dir.join("b.desktop"),
            "[Desktop Entry]\nName=App B\nExec=b\n",
        )
        .expect("fixture");
        assert_ne!(fingerprint(&m.dirs), first);
        m.open();
        assert_eq!(m.index.apps().len(), 2);
        std::fs::remove_dir_all(&dir).expect("temp dir");
    }

    /// Mutation check: have the fingerprint be the newest time and the count.
    #[test]
    fn an_update_that_keeps_its_time_is_read() {
        let dir =
            std::env::temp_dir().join(format!("icedtea-launcher-fprem-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        // As Flatpak and Nix do it: every file has the same time.
        let write = |id: &str, name: &str| {
            let new = dir.join("new");
            let entry = format!("[Desktop Entry]\nName={name}\nExec={id}\n");
            std::fs::write(&new, entry).expect("fixture");
            let file = std::fs::File::options().write(true).open(&new);
            let then = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1);
            file.and_then(|file| file.set_modified(then))
                .expect("a time");
            std::fs::rename(&new, dir.join(format!("{id}.desktop"))).expect("fixture");
        };
        write("a", "App A");
        write("b", "App B");
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        m.dirs = vec![dir.clone()];
        m.open();
        let name = |m: &LauncherModel, id: &str| m.index.find(id).map(|app| app.name.clone());
        assert_eq!(name(&m, "b").as_deref(), Some("App B"));
        write("b", "New B");
        m.open();
        assert_eq!(name(&m, "b").as_deref(), Some("New B"));
        // One that goes leaves the others as they were.
        std::fs::remove_file(dir.join("a.desktop")).expect("fixture");
        m.open();
        assert_eq!(m.index.apps().len(), 1);
        assert!(m.index.find("b").is_some());
        std::fs::remove_dir_all(&dir).expect("temp dir");
    }

    #[test]
    fn opening_with_a_missing_dir_yields_an_empty_index_without_panicking() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        m.dirs = vec![std::path::PathBuf::from("/nonexistent-icedtea-dir")];
        m.open();
        assert!(m.open);
        assert!(m.index.apps().is_empty());
    }

    #[test]
    fn launcher_msg_is_send_for_the_cross_thread_inbox() {
        fn assert_send<T: Send>() {}
        assert_send::<LauncherMsg>();
    }

    /// The supervisor thread ends when the panel drops its control channel
    /// — the same shape as `main.rs`'s forward-thread test. No surface is
    /// ever opened here (no `Open` is sent), so this stays hermetic with or
    /// without a compositor.
    #[test]
    fn the_supervisor_ends_when_the_panel_drops_its_channel() {
        use std::time::{Duration, Instant};

        let (_inbox, panel_tx) =
            icedtea_ui::view::Inbox::<crate::panel::Msg>::new().expect("panel inbox");
        let (tx, rx) = crossbeam_channel::unbounded();
        let handle = std::thread::spawn(move || {
            supervise(
                rx,
                panel_tx,
                "bottom".to_string(),
                no_icons(),
                Arc::default(),
            )
        });
        drop(tx);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !handle.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(handle.is_finished(), "the supervisor must end once told to");
        handle.join().expect("supervisor thread");
    }

    // Mutation check: look for something every so often.
    #[test]
    fn the_supervisor_sleeps_until_there_is_something_to_do() {
        use std::time::Duration;

        const NAME: &str = "idle-supervisor";
        let sleeps = || {
            let tasks = std::fs::read_dir("/proc/self/task").expect("our threads");
            let mut found = tasks.filter_map(|task| {
                let status = std::fs::read_to_string(task.ok()?.path().join("status")).ok()?;
                let of = |key: &str| status.lines().find_map(|line| line.strip_prefix(key));
                let sleeps = of("voluntary_ctxt_switches:")?.trim().parse::<u32>().ok()?;
                (of("Name:")?.trim() == NAME).then_some(sleeps)
            });
            found.next().expect("the supervisor")
        };
        let (_inbox, panel_tx) =
            icedtea_ui::view::Inbox::<crate::panel::Msg>::new().expect("panel inbox");
        let (tx, rx) = crossbeam_channel::unbounded();
        let supervisor = std::thread::Builder::new()
            .name(NAME.to_string())
            .spawn(move || {
                supervise(
                    rx,
                    panel_tx,
                    "bottom".to_string(),
                    no_icons(),
                    Arc::default(),
                )
            })
            .expect("a thread");
        std::thread::sleep(Duration::from_millis(300));
        let before = sleeps();
        std::thread::sleep(Duration::from_secs(1));
        assert!(sleeps() - before <= 1, "{} times", sleeps() - before);
        drop(tx);
        supervisor.join().expect("supervisor thread");
    }

    /// A `Close` with no live menu is a no-op: the supervisor stays up for
    /// the next `Open` instead of exiting or panicking.
    #[test]
    fn close_with_no_live_menu_is_a_noop() {
        use std::time::{Duration, Instant};

        let (_inbox, panel_tx) =
            icedtea_ui::view::Inbox::<crate::panel::Msg>::new().expect("panel inbox");
        let (tx, rx) = crossbeam_channel::unbounded();
        let handle = std::thread::spawn(move || {
            supervise(
                rx,
                panel_tx,
                "bottom".to_string(),
                no_icons(),
                Arc::default(),
            )
        });
        tx.send(LauncherCtl::Close).expect("control channel");
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            !handle.is_finished(),
            "a stray Close must not kill the supervisor"
        );
        drop(tx);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !handle.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        handle.join().expect("supervisor thread");
    }

    #[test]
    fn a_fresh_model_opens_in_pinned_mode() {
        let wm = Rc::new(MockWm::ok());
        let m = LauncherModel::new(wm);
        assert_eq!(
            m.mode(),
            Mode::Pinned,
            "the default empty-query view is Pinned"
        );
    }

    #[test]
    fn sections_are_empty_until_something_is_recorded() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        m.index = DesktopIndex::from_entries(vec![entry("a", "Alpha"), entry("b", "Beta")]);
        assert!(
            m.sections().is_empty(),
            "an untouched recency store yields no section headers, not empty ones"
        );
    }

    #[test]
    fn sections_split_recent_from_most_used_and_cap() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        let ids: Vec<String> = (0..12).map(|i| format!("app{i}")).collect();
        let entries: Vec<DesktopEntry> =
            ids.iter().map(|id| entry(id, &id.to_uppercase())).collect();
        m.index = DesktopIndex::from_entries(entries);
        // app0..app3 launched many times (most used); app4..app11 launched
        // last (recent). Order of `record` drives `seen`; repeat count
        // drives `adaptive_score`. The recent batch must outnumber
        // SECTION_CAP, or the top-SECTION_CAP window spills back into the
        // most-used batch and the two sections overlap.
        for _ in 0..5 {
            for id in &ids[0..4] {
                m.recency.record(id);
            }
        }
        for id in &ids[4..12] {
            m.recency.record(id);
        }
        let sections = m.sections();
        assert_eq!(sections.len(), 2, "two headers once recency exists");
        assert_eq!(sections[0].title, "Recent");
        assert_eq!(sections[1].title, "Most used");
        let most_used: Vec<&str> = sections[1].ids.iter().map(String::as_str).collect();
        assert_eq!(
            most_used,
            vec!["app2", "app3", "app0", "app1", "app10", "app11"],
            "Most used ranks by adaptive_score, not last-seen: the 5x batch \
             first (app2/app3 edge app0/app1 on decay), then the freshest \
             once-launched apps"
        );
        assert!(
            sections[0].ids.iter().all(|id| !ids[0..4].contains(id)),
            "the most-recently-recorded set is the last batch, not the most used"
        );
        assert_eq!(
            sections[0].ids.len(),
            SECTION_CAP,
            "a recent batch larger than the cap truncates to SECTION_CAP"
        );
        assert!(
            sections[0].ids.len() <= SECTION_CAP && sections[1].ids.len() <= SECTION_CAP,
            "each section is capped"
        );
    }

    #[test]
    fn alphabet_buckets_by_first_letter_ascending_with_hash_last() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        m.index = DesktopIndex::from_entries(vec![
            entry("z", "zed"),
            entry("a2", "Atlas"),
            entry("a1", "Apple"),
            entry("b1", "Bravo"),
            entry("n", "7zip"),
        ]);
        let alphabet = m.alphabet();
        let letters: Vec<char> = alphabet.iter().map(|(c, _)| *c).collect();
        assert_eq!(letters, vec!['A', 'B', 'Z', '#'], "ascending, '#' last");
        let a: Vec<&String> = alphabet[0].1.iter().collect();
        assert_eq!(
            a,
            vec!["a1", "a2"],
            "two apps under 'A' go by name, not in index order"
        );
        let hash: Vec<&String> = alphabet[3].1.iter().collect();
        assert_eq!(hash, vec!["n"], "a non-alphabetic name buckets under '#'");
    }

    /// Low 9 / spec §3: "non-alphabetic" buckets under `'#'`, so a non-ASCII
    /// letter buckets by its own letter rather than as `'#'`.
    #[test]
    fn alphabet_buckets_non_ascii_letters_by_their_own_letter() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        m.index = DesktopIndex::from_entries(vec![
            entry("e", "Émile"),
            entry("a", "Apple"),
            entry("n", "7zip"),
        ]);
        let alphabet = m.alphabet();
        let letters: Vec<char> = alphabet.iter().map(|(c, _)| *c).collect();
        assert_eq!(
            letters,
            vec!['A', 'É', '#'],
            "É is a letter (own bucket); 7zip is non-alphabetic (# last)"
        );
        assert_eq!(alphabet[1].1, vec!["e".to_string()]);
    }

    /// Critical 1 (spec §1): the rail's Files and Settings buttons fold the
    /// actions that reach `$HOME` and the settings app. Deleting either
    /// `.on_click` leaves `fire_unit` `None` and fails this.
    #[test]
    fn the_rail_files_and_settings_actions_fold_their_messages() {
        use icedtea_ui::view::EventKind;
        let (m, _) = seeded();
        let v = view(&m);
        let files = by_id(&v, "launcher_rail_files")
            .expect("the Files rail action")
            .handlers
            .fire_unit(EventKind::Click);
        assert!(matches!(files, Some(LauncherMsg::OpenHome)));
        let settings = by_id(&v, "launcher_rail_settings")
            .expect("the Settings rail action")
            .handlers
            .fire_unit(EventKind::Click);
        assert!(matches!(settings, Some(LauncherMsg::OpenSettings)));
    }

    /// `OpenHome` opens `$HOME` through the same injected file seam a file
    /// result uses. Deleting the fold (or making it a no-op) fails the
    /// recorder assertion.
    #[test]
    fn open_home_opens_the_home_directory_through_the_file_seam() {
        let (mut m, _) = seeded();
        let home = std::env::var("HOME").expect("HOME is set in the test environment");
        let opened: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let sink = opened.clone();
        m.file_open = Rc::new(move |path| {
            sink.borrow_mut().push(path.to_string());
            Ok(())
        });
        let cmd = update(&mut m, LauncherMsg::OpenHome);
        assert_eq!(
            opened.borrow().as_slice(),
            [home.as_str()],
            "the rail's Files action must open $HOME"
        );
        assert!(quits(&cmd), "a successful open closes the launcher");
    }

    /// `OpenHome`'s failure path surfaces the cause as a status line (spec §1
    /// and Error handling), never a silent no-op.
    #[test]
    fn open_home_failure_reports_a_status_line() {
        let (mut m, _) = seeded();
        m.open = true;
        m.file_open = Rc::new(|_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "no registered handler",
            ))
        });
        let cmd = update(&mut m, LauncherMsg::OpenHome);
        let status = m.status.clone().expect("a status line");
        assert!(
            status.contains("Could not open"),
            "the failure surfaces: {status}"
        );
        assert!(!quits(&cmd), "a failed open leaves the menu up");
    }

    /// It is the program that is missing, and not the folder.
    // Mutation check: say it like any other failure.
    #[test]
    fn a_missing_opener_is_named_and_not_the_folder() {
        let (mut m, _) = seeded();
        m.open = true;
        m.file_open = Rc::new(|path| Opener::default().open("/nonexistent/xdg-open", path));
        let dir = std::env::temp_dir().display().to_string();
        let _ = m.open_file(&dir);
        let status = m.status.clone().expect("a status line");
        assert!(
            status.contains("xdg-open") && status.contains("not installed"),
            "{status}"
        );
        assert!(!status.contains(&dir), "{status}");
    }

    /// `xdg-open` says only after a while that there is no program for it.
    // Mutation check: take it in a menu that closes.
    #[test]
    fn what_was_not_opened_is_said_in_the_menu_that_is_open() {
        let (mut m, _) = seeded();
        let failure = Unseen::of_folder();
        let _ = update(&mut m, LauncherMsg::OpenFailed(failure.clone()));
        assert_eq!(m.status, None, "it is not open");
        m.open = true;
        m.logout_armed.set(true);
        let done = update(&mut m, LauncherMsg::OpenFailed(failure.clone()));
        assert!(matches!(done, Cmd::None), "it stays open");
        assert_eq!(m.status.as_deref(), Some("Could not open Music."));
        assert!(m.logout_armed.get(), "the user did nothing");
        assert_eq!(failure.show(), None, "once");
    }

    fn folder(dir: UserDir, path: &std::path::Path) -> Folder {
        Folder {
            dir,
            name: path.file_name().unwrap().to_str().unwrap().to_string(),
            path: path.display().to_string(),
        }
    }

    /// The folders are between the user and Files, each with its name and icon. A click opens it.
    // Mutation check: open Files instead, or leave out the look whether it is there.
    #[test]
    fn the_rail_has_the_folders_of_the_user_and_opens_them() {
        use icedtea_ui::view::EventKind;
        let dir = tempfile::tempdir().expect("a home");
        let (music, videos) = (dir.path().join("Musik"), dir.path().join("Videos"));
        std::fs::create_dir(&music).expect("a folder");
        let (mut m, _) = seeded();
        m.open = true;
        m.folder_answer = std::time::Duration::from_secs(60);
        let opened: Rc<RefCell<Vec<String>>> = Rc::default();
        let sink = opened.clone();
        m.file_open = Rc::new(move |path| {
            sink.borrow_mut().push(path.to_string());
            Ok(())
        });
        let folders = vec![
            folder(UserDir::Music, &music),
            folder(UserDir::Videos, &videos),
        ];
        let done = update(&mut m, LauncherMsg::FoldersRead(folders));
        assert!(matches!(done, Cmd::None), "the focus stays where it is");
        let v = view(&m);
        let actions = by_id(&v, "launcher_rail_actions").expect("the rail");
        let ids = actions.children.iter();
        let ids: Vec<_> = ids
            .filter_map(|child| child.props.str(PropName::Id))
            .collect();
        let expected = [
            "launcher_user",
            "launcher_rail_music",
            "launcher_rail_videos",
            "launcher_rail_files",
            "launcher_rail_settings",
        ];
        assert_eq!(ids, expected);
        let button = &actions.children[1];
        assert_eq!(button.props.str(PropName::Tooltip), Some("Musik"));
        let icon = icon_name(&button.children[0]);
        assert_eq!(icon.as_deref(), Some("folder-music-symbolic"));

        let click = |at: usize| actions.children[at].handlers.fire_unit(EventKind::Click);
        let done = update(&mut m, click(2).expect("it folds"));
        let status = m.status.clone().expect("a status line");
        assert!(!quits(&done) && opened.borrow().is_empty());
        assert!(
            status.contains("Could not open") && status.contains(&*videos.to_string_lossy()),
            "{status}"
        );
        assert!(quits(&update(&mut m, click(1).expect("it folds"))));
        assert_eq!(*opened.borrow(), [music.display().to_string()]);
    }

    /// The folders and files come when they come, and Enter opens what the user has seen.
    // Mutation check: put them in without `keep_selection`, or search no folders.
    #[test]
    fn a_folder_is_found_by_its_name_and_moves_no_selection() {
        let dir = tempfile::tempdir().expect("a home");
        let music = dir.path().join("Musicals");
        std::fs::create_dir(&music).expect("a folder");
        std::fs::write(dir.path().join("musicals.txt"), b"x").expect("a file");
        let files = FilesProvider::scan(&[dir.path().to_path_buf()], 10);
        let titles = |m: &LauncherModel| -> Vec<String> {
            m.results().into_iter().map(|result| result.title).collect()
        };
        let (mut m, _) = seeded();
        let _ = update(&mut m, LauncherMsg::SearchFocused(true));
        let _ = update(&mut m, LauncherMsg::SearchChanged("musicals".into()));
        let _ = update(&mut m, LauncherMsg::FilesRead(files.into()));
        assert_eq!(titles(&m), ["musicals.txt"]);
        let _ = update(&mut m, LauncherMsg::MoveDown);
        let _ = update(&mut m, LauncherMsg::MoveUp);
        let before = m.selected.map(|at| titles(&m)[at].clone());
        let folders = vec![folder(UserDir::Music, &music)];
        let _ = update(&mut m, LauncherMsg::FoldersRead(folders));
        assert_eq!(titles(&m), ["Musicals", "musicals.txt"]);
        let after = m.selected.map(|at| titles(&m)[at].clone());
        assert_eq!(after, before.or(Some("musicals.txt".to_string())));
        let row = result_node_id(ProviderKind::File, &music.display().to_string());
        let v = view(&m);
        let row = by_id(&v, &row).expect("its row");
        let icon = icon_name(&row.children[0].children[0]);
        assert_eq!(icon.as_deref(), Some("folder-music-symbolic"));
        assert_eq!(m.files.as_ref().map(|files| files.len()), Some(1));
    }

    /// The focus is on a button of the rail while a search shows. What comes by itself leaves it
    /// there, and Enter to it.
    // Mutation check: select in `keep_selection` what a search would open, wherever the focus is.
    #[test]
    fn news_take_no_focus_from_a_button() {
        let dir = tempfile::tempdir().expect("a home");
        let first = dir.path().join("fire");
        std::fs::create_dir(&first).expect("a folder");
        std::fs::write(dir.path().join("fire.txt"), b"x").expect("a file");
        let files = FilesProvider::scan(&[dir.path().to_path_buf()], 10);
        let used = LauncherConfig {
            recency: [("firetools".to_string(), (9, 9))].into(),
            ..LauncherConfig::default()
        };
        let loaded = Loaded {
            launcher: used.clone(),
            ..Loaded::default()
        };
        for news in [
            LauncherMsg::FoldersRead(vec![folder(UserDir::Music, &first)]),
            LauncherMsg::FilesRead(files.into()),
            LauncherMsg::ConfigCame(loaded.into()),
            LauncherMsg::StoreChanged((LauncherConfig::default(), used).into()),
        ] {
            let what = format!("{news:?}");
            for is_searching in [false, true] {
                let (mut m, _) = seeded();
                m.reset(&LauncherConfig::default());
                let _ = update(&mut m, LauncherMsg::SearchChanged("fire".into()));
                let _ = update(&mut m, LauncherMsg::SearchFocused(is_searching));
                let opens = |m: &LauncherModel| m.results()[m.selected.unwrap_or(0)].id.clone();
                let before = opens(&m);
                let done = update(&mut m, news.clone());
                assert!(matches!(done, Cmd::None), "{what}");
                match is_searching {
                    true => assert_eq!(opens(&m), before, "{what}"),
                    false => assert_eq!(m.selected, None, "{what}"),
                }
            }
        }
    }

    /// The unset/empty `$HOME` guard is where the "no home" judgement is
    /// made; it is a status line rather than a silent no-op.
    #[test]
    fn home_from_env_rejects_an_unset_or_empty_home() {
        assert_eq!(home_from_env(Err(std::env::VarError::NotPresent)), None);
        assert_eq!(home_from_env(Ok(String::new())), None);
        assert_eq!(
            home_from_env(Ok("/home/tester".to_string())),
            Some("/home/tester".to_string())
        );
    }

    /// The Settings rail action takes the same path a settings search result does
    /// (`spawn_settings`), to no page in particular. Deleting the fold fails the recorded spawn.
    #[test]
    fn the_settings_rail_action_spawns_the_settings_app() {
        let (mut m, wm) = seeded();
        m.open = true;
        let cmd = update(&mut m, LauncherMsg::OpenSettings);
        assert_eq!(wm.spawns.borrow().as_slice(), ["settings:".to_string()]);
        assert!(
            quits(&cmd),
            "a successful settings spawn closes the launcher"
        );
    }

    /// Enter opens the settings on the page that was searched for.
    // Mutation check: call `spawn_settings("")` for a result.
    #[test]
    fn a_settings_page_that_is_found_is_the_one_that_opens() {
        for (query, page) in [("monitor", "displays"), ("keybindings", "keybindings")] {
            let (mut m, wm) = seeded();
            m.open = true;
            let _ = update(&mut m, LauncherMsg::SearchChanged(query.into()));
            let cmd = update(&mut m, LauncherMsg::SearchActivated);
            assert_eq!(*wm.spawns.borrow(), [format!("settings:{page}")]);
            assert!(quits(&cmd));
        }
    }

    /// Important 2 / spec §2: the A–Z list is a single *scrollable* list, so
    /// it is wrapped in the toolkit's scroll container. Removing the wrapper
    /// leaves the outer node a plain box and fails this.
    #[test]
    fn the_az_list_is_wrapped_in_a_scroll_container() {
        let (m, _) = seeded();
        let allapps = all_apps(&m);
        let scroller =
            by_id(&allapps, "launcher_allapps_scroll").expect("#launcher_allapps_scroll");
        assert_eq!(
            scroller.kind,
            Kind::ScrolledWindow,
            "the A–Z list must sit in a scroll container"
        );
        assert!(
            by_id(scroller, "launcher_allapps").is_some(),
            "the list (letter headers, letter-jump key map) stays inside the scroller"
        );
        assert!(
            by_id(scroller, "launcher_back").is_none(),
            "the way back must not scroll out of reach"
        );
    }

    /// Low 8: the content header names the mode rather than always claiming
    /// "Pinned" over search results.
    #[test]
    fn the_content_header_titles_results_in_results_mode() {
        let (mut m, _) = seeded();
        let title = |m: &LauncherModel| {
            by_id(&view(m), "launcher_content_title")
                .and_then(|node| node.props.str(PropName::Label))
                .map(str::to_string)
        };
        assert_eq!(title(&m).as_deref(), Some("Pinned"));
        // All apps are the tiles as long as none is pinned, which are not called pinned.
        let mut none = seeded().0;
        (none.pins, none.tiles) = (PinStore::default(), TileStore::default());
        assert_eq!(title(&none).as_deref(), Some("Apps"));
        let _ = update(&mut none, LauncherMsg::SetPinned("music".into(), true));
        assert_eq!(title(&none).as_deref(), Some("Pinned"));
        assert!(
            by_id(&view(&none), "app_firefox").is_some(),
            "the others are listed"
        );
        let _ = update(&mut m, LauncherMsg::SearchChanged("mus".into()));
        assert_eq!(m.mode(), Mode::Results);
        assert_eq!(title(&m).as_deref(), Some("Results"));
    }

    /// Low 10: the tile menu's Unpin from Start on a target the index no
    /// longer holds sets a status line, like the other vanished-target arms.
    #[test]
    fn unpin_from_start_on_a_vanished_tile_reports_a_status_line() {
        let (mut m, _) = seeded();
        m.open = true;
        m.menu = Some(ContextMenu {
            target: MenuTarget::Tile { id: "ghost".into() },
            anchor: (0.0, 0.0),
        });
        let _ = update(&mut m, LauncherMsg::UnpinFromStart("ghost".into()));
        let status = m.status.clone().expect("a status line");
        assert!(status.contains("ghost"), "names the vanished id: {status}");
        assert!(m.menu.is_none(), "the menu still closes");
        // A live id is not a status line: it just unpins.
        m.status = None;
        let _ = update(&mut m, LauncherMsg::UnpinFromStart("firefox".into()));
        assert!(m.status.is_none(), "a live tile just unpins");
        assert!(m.tiles.groups().is_empty(), "the tile is gone");
    }

    /// Low 11: the `MenuAnchorReady` early return drops a stale pending
    /// anchor instead of leaving it behind.
    #[test]
    fn menu_anchor_ready_drops_a_stale_pending_anchor() {
        let (mut m, _) = seeded();
        *m.menu_pending.borrow_mut() = Some(("app_music".into(), (1.0, 2.0)));
        // No menu open: the early return fires.
        let cmd = update(&mut m, LauncherMsg::MenuAnchorReady);
        assert!(matches!(cmd, Cmd::None));
        assert!(
            m.menu_pending.borrow().is_none(),
            "the early return must clear the pending anchor"
        );
    }

    /// Spec §4 / Minor 4: tiles pack into a row-major grid, not a vertical
    /// stack. Two size-1 tiles share a row; a size-2 tile spans two columns
    /// (its width request is two `TILE_PX` units).
    #[test]
    fn tiles_pack_into_a_row_major_grid() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        m.index = DesktopIndex::from_entries(vec![
            entry("a", "Alpha"),
            entry("b", "Beta"),
            entry("big", "Big"),
        ]);
        m.tiles
            .ingest("Small", &["a".to_string(), "b".to_string()], 1);
        m.tiles.ingest("Wide", &["big".to_string()], 2);
        let v = view(&m);
        let grid = by_id(&v, "tile_grid_Small").expect("the Small grid");
        assert_eq!(
            grid.children.len(),
            1,
            "two size-1 tiles fit one row of {TILE_COLUMNS}"
        );
        let row_ids: Vec<&str> = grid.children[0]
            .children
            .iter()
            .filter_map(|child| child.props.str(PropName::Id))
            .collect();
        assert_eq!(row_ids, ["tile_a", "tile_b"], "both tiles share the row");
        let small = by_id(&v, "tile_a").expect("tile_a");
        assert_eq!(
            small.props.float(PropName::WidthRequest, 0.0),
            f64::from(TILE_PX - TILE_CHROME_PX),
            "a size-1 tile is one column"
        );
        let wide = by_id(&v, "tile_grid_Wide").expect("the Wide grid");
        assert_eq!(wide.children.len(), 1, "a size-2 tile takes half a row");
        let big = by_id(&v, "tile_big").expect("tile_big");
        assert_eq!(
            big.props.float(PropName::WidthRequest, 0.0),
            f64::from(2 * TILE_PX + TILE_GAP_PX - TILE_CHROME_PX),
            "a size-2 tile spans two columns and the gap between them"
        );
    }

    /// A tile is never wider than the grid, whatever `size` the config has for
    /// its group, and the config keeps it.
    // Mutation check: cap `tile_span` at more than TILE_COLUMNS, or `size` in
    // `seed`.
    #[test]
    fn a_tile_is_at_most_as_wide_as_the_grid() {
        for size in [4, 5, 1024, u32::MAX] {
            let mut m = LauncherModel::new(Rc::new(MockWm::ok()));
            m.index = DesktopIndex::from_entries(vec![entry("a", "Alpha"), entry("b", "Beta")]);
            let config = icedtea_registry_schema::LauncherConfig {
                tile_groups: vec![icedtea_registry_schema::TileGroup {
                    name: "Huge".into(),
                    ids: vec!["a".into(), "b".into()],
                    size,
                }],
                ..Default::default()
            };
            m.seed(&config);
            let v = view(&m);
            let tile = by_id(&v, "tile_a").expect("a tile");
            assert_eq!(
                tile.props.float(PropName::WidthRequest, 0.0),
                f64::from(4 * TILE_PX + 3 * TILE_GAP_PX - TILE_CHROME_PX),
                "{size}"
            );
            let rows = &by_id(&v, "tile_grid_Huge").expect("a grid").children;
            assert_eq!(rows.len(), 2, "{size}: a row each");
            assert_eq!(m.snapshot().tile_groups, config.tile_groups);
        }
    }

    /// Spec §1 / Minor 5: the user chip's initial is a badge, not a bare
    /// label. Removing the class (or the CSS rule it targets) drops the
    /// circular chrome.
    #[test]
    fn the_user_chip_initial_carries_the_badge_class() {
        let (m, _) = seeded();
        let v = view(&m);
        assert!(
            by_id(&v, "launcher_user_initial").is_some(),
            "the chip renders its initial as an addressable node"
        );
        let found = classes(&v, "launcher_user_initial");
        assert!(
            found.iter().any(|class| class == "user-initial"),
            "the initial must carry the `.user-initial` badge class: {found:?}"
        );
    }

    /// One app pinned, listed and tiled has three rows; the arrows and the
    /// viewport follow the one the selection is actually in.
    #[test]
    fn the_selection_knows_which_pane_it_is_in() {
        let (mut m, _) = seeded();
        let at = |m: &LauncherModel| selected_node_id(m, &m.results()).expect("a selection");
        for _ in 0..3 {
            let _ = update(&mut m, LauncherMsg::MoveDown);
        }
        assert_eq!(at(&m), "app_firefox");
        let _ = update(&mut m, LauncherMsg::MoveLeft);
        assert_eq!(at(&m), "tile_firefox");
        let _ = update(&mut m, LauncherMsg::MoveLeft);
        assert_eq!(at(&m), "pinned_firefox", "Left must not stick on the tiles");
        let _ = update(&mut m, LauncherMsg::MoveRight);
        assert_eq!(at(&m), "tile_firefox");
        let _ = update(&mut m, LauncherMsg::MoveRight);
        assert_eq!(at(&m), "app_firefox");
    }

    /// The index is ordered by desktop id, the A–Z list by name.
    #[test]
    fn the_arrows_follow_the_a_to_z_order() {
        let mut m = LauncherModel::new(Rc::new(MockWm::ok()));
        m.index = DesktopIndex::from_entries(vec![
            entry("firefox", "Firefox"),
            entry("org.gnome.Calculator", "Calculator"),
            entry("vlc", "VLC"),
        ]);
        let _ = update(&mut m, LauncherMsg::AllAppsToggled);
        let mut seen = Vec::new();
        for _ in 0..3 {
            let _ = update(&mut m, LauncherMsg::MoveDown);
            seen.push(m.results()[m.selected.expect("a selection")].title.clone());
        }
        assert_eq!(seen, ["Calculator", "Firefox", "VLC"]);
    }

    /// Sibling rows sharing a key make the reconciler rebuild one of them on
    /// every update, dropping its focus.
    #[test]
    fn an_app_in_both_sections_gets_two_row_keys() {
        let (mut m, _) = seeded();
        m.recency.record("firefox");
        let v = view(&m);
        let key = |id: &str| by_id(&v, id).expect("a section row").key.clone();
        let (recent, used) = (
            key("section_recent_firefox"),
            key("section_most_used_firefox"),
        );
        assert!(recent.is_some() && recent != used, "{recent:?} / {used:?}");
    }

    #[test]
    fn unpinning_a_tile_removes_the_tile_and_keeps_the_pin() {
        let (mut m, _) = seeded();
        let _ = update(&mut m, LauncherMsg::UnpinFromStart("firefox".into()));
        assert!(by_id(&view(&m), "tile_firefox").is_none());
        assert!(m.tiles.groups().is_empty(), "the emptied group goes too");
        assert!(m.pins.is_pinned("firefox"));
    }

    #[test]
    fn a_tile_has_two_lines_for_a_name() {
        let lines = |name| tile_lines(name, 12);
        assert_eq!(lines("Files"), ["Files"]);
        assert_eq!(lines("Text Editor"), ["Text Editor"]);
        assert_eq!(
            lines("LibreOffice Writer Writer"),
            ["LibreOffice", "Writer Writ\u{2026}"]
        );
        assert_eq!(lines("Document Viewer"), ["Document", "Viewer"]);
        assert_eq!(lines("Twelve cells x"), ["Twelve cells", "x"]);
        assert_eq!(lines("Thunderbirdmailer"), ["Thunderbirdm", "ailer"]);
        assert_eq!(lines("日本語版日本語版"), ["日本語版日本", "語版"]);
        assert_eq!(lines("a\nb"), ["ab"]);
        assert_eq!(lines(""), [""]);
    }

    /// Wherever a name is cut its tooltip and accessible name are all of it;
    /// one that is only broken in two is still read as one.
    // Mutation check: drop `in_full` from any of its callers and that one
    // fails.
    #[test]
    fn a_cut_name_is_told_in_full() {
        let long = "An application with a name that goes on well past what any row of this menu has room for";
        let mut m = LauncherModel::new(Rc::new(MockWm::ok()));
        m.index = DesktopIndex::from_entries(vec![
            entry("long", long),
            entry("two", "Document Viewer"),
            entry("short", "Files"),
        ]);
        for id in ["long", "two", "short"] {
            m.pins.pin(id);
        }
        m.tiles.ingest(long, &["long".to_string()], 2);
        let v = view(&m);
        let told = |v: &View<LauncherMsg>, id: &str| {
            let node = by_id(v, id).unwrap_or_else(|| panic!("no {id}"));
            let tooltip = node.props.str(PropName::Tooltip).map(str::to_owned);
            let name = node.props.str(PropName::AccessibleName);
            (tooltip, name.map(str::to_owned))
        };
        let both = |text: &str| (Some(text.to_owned()), Some(text.to_owned()));
        let header = format!("tile_group_header_{long}");
        for id in ["pinned_long", "tile_long", "app_long", header.as_str()] {
            assert_eq!(told(&v, id), both(long), "{id}");
        }
        let two = Some("Document Viewer".to_owned());
        assert_eq!(told(&v, "pinned_two"), (None, two), "shown whole");
        for id in ["pinned_short", "app_two"] {
            assert_eq!(told(&v, id), (None, None), "{id}");
        }
        for (title, subtitle, expected) in [
            (long, "/tmp", both(&format!("{long}, /tmp"))),
            ("a.txt", long, both(&format!("a.txt, {long}"))),
            ("a.txt", "/tmp", (None, Some("a.txt, /tmp".to_owned()))),
        ] {
            let result = SearchResult {
                kind: ProviderKind::File,
                id: "f".into(),
                title: title.into(),
                subtitle: Some(subtitle.into()),
                score: 0,
                weight: 0,
            };
            let row = result_button("file", "icon", &result, false, None);
            assert_eq!(
                told(&row, &result_node_id(ProviderKind::File, "f")),
                expected
            );
        }
    }

    #[test]
    fn a_long_name_is_cut_with_an_ellipsis() {
        assert_eq!(row_text("Firefox", 7), "Firefox");
        assert_eq!(row_text("Firefox ESR", 7), "Firefo\u{2026}");
        assert_eq!(row_text("a\nb", 7), "ab");
        assert_eq!(row_text("Tiếng Việt", 10), "Tiếng Việt");
        assert_eq!(row_text("A–B’s “C”", 9), "A–B’s “C”");
        assert_eq!(row_text("日本語", 6), "日本語");
        assert_eq!(row_text("日本語版", 6), "日本\u{2026}");
    }

    /// The debounced copy of an edit arrives up to 150 ms after it.
    #[test]
    fn a_repeated_search_text_changes_nothing() {
        let (mut m, _) = seeded();
        let _ = update(&mut m, LauncherMsg::SearchChanged("fi".into()));
        let _ = update(&mut m, LauncherMsg::MoveDown);
        let _ = update(&mut m, LauncherMsg::SearchChanged("fi".into()));
        assert_eq!(m.selected, Some(1));
        let _ = update(&mut m, LauncherMsg::SearchChanged(String::new()));
        let _ = update(&mut m, LauncherMsg::AllAppsToggled);
        let _ = update(&mut m, LauncherMsg::SearchChanged(String::new()));
        assert_eq!(m.mode(), Mode::AllApps);
    }

    #[test]
    fn sections_list_only_installed_apps() {
        let (mut m, _) = seeded();
        m.recency.record("music");
        for n in 0..SECTION_CAP {
            m.recency.record(&format!("uninstalled{n}"));
        }
        for section in m.sections() {
            assert_eq!(section.ids, ["music"], "{}", section.title);
        }
        m.index = DesktopIndex::from_entries(Vec::new());
        assert!(m.sections().is_empty(), "no bare headers");
    }

    /// The menu's own scan and the resolver's agree, and an icon installed
    /// between two opens shows in the second.
    // Mutation check: do not look for changes when asking, or drop the
    // `IconsResolved` fold, and the last assertion sees the generic icon.
    #[test]
    fn opening_the_menu_resolves_every_icon_again_when_they_changed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let theme = dir.path().join("hicolor/48x48/apps");
        std::fs::create_dir_all(&theme).expect("a theme");
        std::fs::write(
            dir.path().join("hicolor/index.theme"),
            "[Icon Theme]\nDirectories=48x48/apps\n[48x48/apps]\nSize=48\n",
        )
        .expect("the theme's index");
        std::fs::write(
            dir.path().join("late.desktop"),
            "[Desktop Entry]\nName=Late\nExec=true\nIcon=late\n",
        )
        .expect("an entry");
        let mut m = LauncherModel::new(Rc::new(MockWm::ok()));
        m.dirs = vec![dir.path().to_path_buf()];
        let dirs = m.dirs.clone();
        let (client, answer) = crate::app_icon::test_client(move || {
            AppIcons::new(
                dirs.clone(),
                icedtea_ui::icons::IconTheme::with_name_and_roots("hicolor", dirs.clone()),
            )
        });
        m.icons = Some(client);
        m.open();
        let _ = update(&mut m, LauncherMsg::IconsResolved(answer()));
        let shown = |m: &LauncherModel| by_id(&view(m), "app_late_image").and_then(icon_name);
        assert_eq!(shown(&m).as_deref(), Some(GENERIC_APP_ICON));
        std::fs::write(
            theme.join("late.svg"),
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"/>"#,
        )
        .expect("install the icon");
        m.open();
        let _ = update(&mut m, LauncherMsg::IconsResolved(answer()));
        assert_eq!(shown(&m).as_deref(), Some("late"));
    }

    /// Tiles move the selection in two dimensions, from pane to pane at their
    /// edges; a list keeps Up and Down to itself.
    // Mutation check: step Down by one tile, wrap Right within the line, or
    // pick the first tile of a shorter line, and a step below lands elsewhere.
    #[test]
    fn the_arrows_go_through_tiles_as_they_are_laid_out() {
        let mut m = LauncherModel::new(Rc::new(MockWm::ok()));
        let ids: Vec<String> = (0..10).map(|n| format!("a{n}")).collect();
        m.index = DesktopIndex::from_entries(ids.iter().map(|id| entry(id, id)).collect());
        let walk = |m: &mut LauncherModel, from: &str, steps: &[(LauncherMsg, &str)]| {
            let mut at = from.to_string();
            for (msg, want) in steps {
                let _ = update(m, msg.clone());
                let now = selected_node_id(m, &m.results()).expect("a selection");
                assert_eq!(&now, want, "{msg:?} from {at}");
                at = now;
            }
        };
        use LauncherMsg::{MoveDown as D, MoveLeft as L, MoveRight as R, MoveUp as U};
        // Nothing pinned: every app in one grid, two lines of four and one of
        // two.
        walk(
            &mut m,
            "nothing",
            &[
                (D, "app_a0"),
                (R, "app_a1"),
                (R, "app_a2"),
                (D, "app_a6"),
                (D, "app_a9"),
                (D, "app_a9"),
                (R, "app_a9"),
                (U, "app_a5"),
                (L, "app_a4"),
                (L, "app_a3"),
                (R, "app_a4"),
                (U, "app_a0"),
                (U, "app_a0"),
                (L, "app_a0"),
            ],
        );
        // Five pinned, then a group of three tiles two columns wide.
        for id in &ids[..5] {
            m.pins.pin(id);
        }
        m.tiles.ingest("Wide", &ids[5..8], 2);
        m.selected = None;
        walk(
            &mut m,
            "nothing",
            &[
                (R, "pinned_a0"),
                (R, "pinned_a1"),
                (R, "pinned_a2"),
                (R, "pinned_a3"),
                (D, "pinned_a4"),
                (R, "tile_a5"),
                (L, "pinned_a4"),
                (U, "pinned_a0"),
                (L, "pinned_a0"),
                (D, "pinned_a4"),
                (D, "tile_a5"),
                (R, "tile_a6"),
                (D, "tile_a7"),
                (U, "tile_a5"),
                (D, "tile_a7"),
                (D, "app_a0"),
                (D, "app_a1"),
                (R, "app_a1"),
                (U, "app_a0"),
                (U, "tile_a7"),
                (D, "app_a0"),
                (L, "tile_a5"),
            ],
        );
    }

    /// Tab and the arrow keys have one position: an arrow key takes the focus along, and what Tab
    /// comes to is what the arrow keys go on from. A search is typed on while they go through
    /// its results.
    // Mutation checks: leave the focus where it is; do not select what has it; have the panel
    // drop that; take the focus from a search; have Tab go on from the search box.
    #[test]
    fn tab_and_the_arrow_keys_share_one_position() {
        use icedtea_ui::view::EventKind;
        let mut m = LauncherModel::new(Rc::new(MockWm::ok()));
        let ids: Vec<String> = (0..10).map(|n| format!("a{n}")).collect();
        m.index = DesktopIndex::from_entries(ids.iter().map(|id| entry(id, id)).collect());
        for id in &ids[..5] {
            m.pins.pin(id);
        }
        let at = |m: &LauncherModel| selected_node_id(m, &m.results());
        let focused = |cmd: Cmd<LauncherMsg>| match cmd {
            Cmd::FocusId(id) => Some(id),
            _ => None,
        };
        // As it opens.
        let _ = update(&mut m, LauncherMsg::SearchFocused(true));
        let cmd = update(&mut m, LauncherMsg::MoveRight);
        assert_eq!(focused(cmd).as_deref(), Some("pinned_a0"));
        // The focus comes to a row of the view, as by Tab.
        let come_to = |m: &mut LauncherModel, id: &str| {
            let v = view(m);
            let row = by_id(&v, id).expect("the row");
            let _ = update(m, LauncherMsg::SearchFocused(false));
            for msg in [
                row.handlers.fire_unit(EventKind::FocusIn),
                Some(LauncherMsg::FocusMoved),
            ] {
                let _ = update(m, msg.expect("it says so"));
            }
            assert_eq!(at(m).as_deref(), Some(id));
        };
        come_to(&mut m, "pinned_a2");
        let cmd = update(&mut m, LauncherMsg::MoveRight);
        assert_eq!(focused(cmd).as_deref(), Some("pinned_a3"));
        // The same app in another pane.
        come_to(&mut m, "app_a2");
        let _ = update(&mut m, LauncherMsg::FocusMoved);
        assert_eq!(at(&m), None, "to something that is no row");

        let _ = update(&mut m, LauncherMsg::SearchFocused(true));
        let _ = update(&mut m, LauncherMsg::SearchChanged("a".to_string()));
        for _ in 0..2 {
            assert_eq!(focused(update(&mut m, LauncherMsg::MoveDown)), None);
        }
        let selected = at(&m).expect("a selection");
        assert_eq!(tab_from(&m), Some(selected.clone()));
        come_to(&mut m, &selected);
        assert_eq!(tab_from(&m), None, "and on from there");
    }

    /// The menu says when an app cannot start for want of a terminal.
    // Mutation check: always say "Could not launch", take a blank setting as it
    // is, or do not look at `launchable`.
    #[test]
    fn a_terminal_app_without_a_terminal_says_so() {
        let mut m = LauncherModel::new(Rc::new(MockWm::failing()));
        let mut vim = entry("vim", "Vim");
        vim.terminal = true;
        // This one would not start in any terminal.
        let mut gone = entry("gone", "Gone");
        gone.terminal = true;
        gone.try_exec = Some("icedtea-no-such-program".into());
        m.index = DesktopIndex::from_entries(vec![vim, gone, entry("files", "Files")]);
        let mut status = |id: &str, terminal: &str| {
            m.terminal = terminal.into();
            let _ = m.launch(id);
            m.status.take().expect("a status")
        };
        assert_eq!(
            status("vim", "icedtea-no-such-terminal -e"),
            "Vim needs a terminal, and icedtea-no-such-terminal is not installed"
        );
        assert_eq!(
            status("vim", "'/no such/term' -e"),
            "Vim needs a terminal, and /no such/term is not installed"
        );
        // Without a setting the compositor tries the default one, which may
        // be installed here.
        let (terminal, _) = terminal_argv("").unwrap();
        let default = if try_exec_resolves(&terminal) {
            "Could not launch Vim".to_string()
        } else {
            format!("Vim needs a terminal, and {terminal} is not installed")
        };
        for blank in ["", " ", "''"] {
            assert_eq!(status("vim", blank), default);
        }
        assert_eq!(status("vim", "sh"), "Could not launch Vim");
        for (id, name) in [("files", "Files"), ("gone", "Gone")] {
            assert_eq!(
                status(id, "icedtea-no-such-terminal"),
                format!("Could not launch {name}")
            );
        }
    }

    /// Enter must not launch a row chosen in a list that is gone, or before
    /// the focus went to something else.
    #[test]
    fn leaving_the_list_or_moving_the_focus_drops_the_selection() {
        for msg in [LauncherMsg::BackToPinned, LauncherMsg::FocusMoved] {
            let (mut m, _) = seeded();
            let _ = update(&mut m, LauncherMsg::AllAppsToggled);
            let _ = update(&mut m, LauncherMsg::LetterJump('m'));
            assert!(m.selected.is_some());
            let _ = update(&mut m, msg);
            assert_eq!(m.selected, None);
        }
    }

    /// Nothing of the popup is left over around the rows, and no row is cut
    /// off, whatever the menu holds.
    #[test]
    fn the_menu_popup_is_as_tall_as_its_rows() {
        use icedtea_ui::anim::{Clock, ManualClock};
        use icedtea_ui::gallery::Theme;
        for theme in [Theme::Dark, Theme::Light] {
            for target in [
                MenuTarget::App { id: "a".into() },
                MenuTarget::Tile { id: "a".into() },
            ] {
                let (mut m, _) = seeded();
                m.menu = Some(ContextMenu {
                    target,
                    anchor: (0.0, 0.0),
                });
                let rows = context_menu_view(&m).children.len();
                let height = menu_height(rows);
                let clock: Rc<dyn Clock> = Rc::new(ManualClock::new());
                let probe = icedtea_ui::view::App::new(m, update, context_menu_view)
                    .probe(
                        (MENU_WIDTH, height),
                        crate::style::sheet_for(theme),
                        icedtea_ui::text::FontDatabase::new(),
                        icedtea_ui::icons::IconTheme::with_name_and_roots("hicolor", vec![]),
                        clock,
                    )
                    .expect("the menu lays out offscreen");
                let boxes: Vec<Rect> = probe
                    .root()
                    .descendants()
                    .filter(|n| n.id().is_some_and(|id| id.as_str().starts_with("menu_")))
                    .filter_map(|n| probe.allocation(&n).map(|a| a.border_box))
                    .collect();
                assert_eq!(boxes.len(), rows);
                let (first, last) = (boxes[0], boxes[rows - 1]);
                assert!(first.y >= 0.0 && first.y <= 12.0, "{first:?} of {height}");
                let below = height as f32 - last.bottom();
                assert!((0.0..=12.0).contains(&below), "{last:?} of {height}");
                assert!(first.width >= MENU_WIDTH as f32 - 24.0, "{first:?}");
            }
        }
    }

    /// The popup opens after the fold that asked for it. A menu closed or
    /// asked for elsewhere in that fold must not get it.
    #[test]
    fn a_menu_popup_that_opens_too_late_is_closed() {
        let open = |id: &str| LauncherMsg::ContextMenuOpened {
            target: MenuTarget::App { id: id.into() },
            at: (0.0, 0.0),
            node: format!("app_{id}"),
        };
        for then in [LauncherMsg::ContextMenuDismissed, open("b")] {
            let (mut m, _) = seeded();
            let _ = update(&mut m, open("a"));
            assert!(matches!(
                update(&mut m, LauncherMsg::MenuAnchorReady),
                Cmd::OpenPopup { .. }
            ));
            let _ = update(&mut m, then);
            let key = PopupKey::from_raw(1);
            let cmd = update(&mut m, LauncherMsg::MenuPopupOpened(key));
            assert!(matches!(cmd, Cmd::ClosePopup(k) if k == key), "{cmd:?}");
            assert!(m.menu_key.is_none());
            // The second menu still opens.
            if m.menu.is_some() {
                assert!(matches!(
                    update(&mut m, LauncherMsg::MenuAnchorReady),
                    Cmd::OpenPopup { .. }
                ));
            }
        }
    }

    /// A menu that did not open is not there to dismiss: typing and Escape
    /// are the launcher's again.
    #[test]
    fn a_menu_popup_that_fails_to_open_leaves_no_menu() {
        use icedtea_ui::view::PopupEvent;
        let open = |id: &str| LauncherMsg::ContextMenuOpened {
            target: MenuTarget::App { id: id.into() },
            at: (0.0, 0.0),
            node: format!("app_{id}"),
        };
        let failed = || menu_popup_message(PopupEvent::OpenFailed).expect("mapped");
        let (mut m, _) = seeded();
        let _ = update(&mut m, open("a"));
        let _ = update(&mut m, LauncherMsg::MenuAnchorReady);
        let _ = update(&mut m, failed());
        assert!(m.menu.is_none() && !m.menu_open.get());
        // One asked for in the meantime is unaffected.
        let _ = update(&mut m, open("a"));
        let _ = update(&mut m, LauncherMsg::MenuAnchorReady);
        let _ = update(&mut m, open("b"));
        let _ = update(&mut m, failed());
        assert!(m.menu.is_some() && m.menu_open.get());
    }

    /// The flyout that is open asks for the second press, in the row that was
    /// pressed. A click elsewhere moves the focus and leaves both, anything
    /// else takes both away.
    // Mutation check: give the popup the state of when it opened, or drop
    // `power_rows`' relabelling, and the first press shows nothing.
    #[test]
    fn the_flyout_asks_for_the_second_press_exactly_while_it_is_armed() {
        let (mut m, _) = seeded();
        let logout = || LauncherMsg::Power(PowerAction::Logout);
        let _ = update(
            &mut m,
            LauncherMsg::ContextMenuOpened {
                target: MenuTarget::Power,
                at: (0.0, 0.0),
                node: "launcher_power".into(),
            },
        );
        let Cmd::OpenPopup { view: flyout, .. } = update(&mut m, LauncherMsg::MenuAnchorReady)
        else {
            panic!("no flyout");
        };
        fn name_of(v: &View<LauncherMsg>) -> Option<&str> {
            let own = v.props.str(PropName::Label);
            own.or_else(|| v.children.iter().find_map(name_of))
        }
        let asks = || {
            let flyout = flyout();
            let row = by_id(&flyout, "power_logout").expect("the row");
            let name = name_of(row).expect("its name");
            let asks = classes(&flyout, "power_logout").contains(&"confirm".to_string());
            assert_eq!(name, if asks { "Confirm log out" } else { "Log out" });
            asks
        };
        assert!(!asks());
        let _ = update(&mut m, logout());
        assert!(asks());
        let _ = update(&mut m, LauncherMsg::MoveDown);
        assert!(!asks());
        let _ = update(&mut m, logout());
        for msg in [
            LauncherMsg::FocusMoved,
            LauncherMsg::SearchFocused(true),
            LauncherMsg::SearchChanged(String::new()),
        ] {
            let _ = update(&mut m, msg);
        }
        assert!(asks());
        assert!(m.asked.is_empty());
        let _ = update(&mut m, logout());
        assert_eq!(m.asked, [PowerAction::Logout]);
    }
}
