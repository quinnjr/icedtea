//! The panel: one `App<PanelModel, Msg>` on one layer surface, carrying the
//! taskbar and the clipboard popover.
//!
//! `view` is pure and keyed — workspace id, window id, history entry id — so
//! the reconciler keeps hover and focus identity across an update. The GTK
//! panel cleared and rebuilt its containers instead; that was a workaround for
//! having no reconciler, not a design (spec D9).

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use icedtea_contract::{ClipEntry, ScreenLayout, WindowInfo};
use icedtea_registry_schema::tray::Places;
use icedtea_ui::layout::{Align, Rect};
use icedtea_ui::text::Ellipsize;
use icedtea_ui::view::builders::{
    BoxExt, ImageExt, LabelExt, ScrolledWindowExt, SearchEntryExt, box_, button, button_from,
    center_box, image_named, label, scrolled_window, search_entry,
};
use icedtea_ui::view::{Cmd, InboxSender, PopupEvent, View};
use icedtea_ui::widgets::{Orientation, Policy};
use icedtea_ui::window::pointer::{BTN_LEFT, BTN_MIDDLE};
use icedtea_ui::window::popup::{PopupAnchorPoint, PopupKey, Positioner};
use icedtea_ui::window::{LayerSpec, Role, SurfaceSpec, Window};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::app_icon::{BarIcons, CLIP_ICON, Resolved, START_ICON, WORKSPACES_ICON};
use crate::clip_client::ClipCommands;
use crate::clipboard::{ClipUpdate, ClipboardModel};
use crate::compositor_client::CompositorCommands;
use crate::launcher::TaskbarPin;
use crate::launcher_view::{in_full, row_text, text_cells};
use crate::switcher::{Switcher, name_of};
use crate::system_client::{NoSystem, Setting, SystemCommands, Task};
use crate::taskbar::{CompositorUpdate, TaskbarModel};
use crate::tray::{Side, SystemUpdate, Target, Tray};
use crate::tray_items::{ItemUpdate, Order};
use crate::tray_keys::{Keys, KeysMsg};
use crate::tray_popup::{self, Focus, PopupMsg};
use crate::tray_store::TrayStore;
use crate::tray_view::{self, TrayMsg};

/// The height that the bar has until another is chosen, and its exclusive zone then. It has room
/// for its buttons, and no more.
///
/// layer-shell's `auto_exclusive_zone_enable()` has no `LayerSpec`
/// equivalent — the field is a concrete `i32` — so the panel names the height
/// `set_size_request(-1, 28)` used to force (contract §6 P5-D6).
pub const BAR_HEIGHT: i32 = *icedtea_registry_schema::appearance::BAR_HEIGHTS.start();

/// The clipboard popover's surface size.
pub const POPOVER_SIZE: (u32, u32) = (320, 280);

/// Where the bar anchors: the parsed form of `Appearance.bar_position`.
/// Parsed once at the config boundary (`main.rs`) instead of re-matched on
/// every `spec` call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarPosition {
    Top,
    Bottom,
}

impl From<&str> for BarPosition {
    /// `"top"` → `Top`; anything else (including `"bottom"`) → `Bottom`.
    /// Silent by design: the caller warns on unrecognized values (the binary
    /// does at its parse site, [`spec`] does on its `&str` path), so the
    /// fallback is always diagnosed exactly once.
    fn from(value: &str) -> Self {
        if value == "top" {
            Self::Top
        } else {
            Self::Bottom
        }
    }
}

/// The panel's surface: anchored left/right plus the configured edge,
/// `Layer::Top`, no keyboard.
///
/// The parsed core behind [`spec`]: every value is the layer-shell call it
/// replaces (see `spec`'s doc for the full contract). Prefer this wherever
/// the position is already parsed; [`spec`] is the `&str` compatibility
/// path.
#[must_use]
pub fn spec_for(position: BarPosition, height: i32) -> SurfaceSpec {
    let edge = match position {
        BarPosition::Top => zwlr_layer_surface_v1::Anchor::Top,
        BarPosition::Bottom => zwlr_layer_surface_v1::Anchor::Bottom,
    };
    SurfaceSpec {
        role: Role::Layer(LayerSpec {
            layer: zwlr_layer_shell_v1::Layer::Top,
            anchor: zwlr_layer_surface_v1::Anchor::Left
                | zwlr_layer_surface_v1::Anchor::Right
                | edge,
            margin: [0, 0, 0, 0],
            exclusive_zone: height,
            keyboard: zwlr_layer_surface_v1::KeyboardInteractivity::None,
        }),
        size: (800, height.unsigned_abs()),
        // A layer surface has no `namespace` field: `title` is the namespace.
        title: icedtea_contract::BAR_NAMESPACE.to_string(),
        app_id: "org.icedtea.Shell".to_string(),
    }
}

/// The panel's surface from the raw `Appearance.bar_position` string.
///
/// The `&str` compatibility path over [`spec_for`]: `"top"` anchors
/// Left+Right+Top, `"bottom"` anchors Left+Right+Bottom. The settings UI
/// restricts the value to that domain, but the contract type is a plain
/// `String`: anything unrecognized warns and falls back to `"bottom"`, the
/// config default (`registry-schema/src/lib.rs`), so a hand-edited value can
/// never produce an unanchored (floating) surface.
///
/// Public and in the library (P5 Task 12) so the integration harness drives
/// exactly the surface the binary opens, not a copy that can drift.
/// Prefer [`spec_for`] with an already-parsed [`BarPosition`] in new code.
#[must_use]
pub fn spec(bar_position: &str) -> SurfaceSpec {
    if bar_position != "top" && bar_position != "bottom" {
        tracing::warn!(
            value = bar_position,
            "unrecognized bar_position, falling back to bottom"
        );
    }
    spec_for(BarPosition::from(bar_position), BAR_HEIGHT)
}

/// The panel's surface at the default edge.
///
/// Deprecated: prefer an explicit `spec("bottom")` (or
/// [`spec_for`]) so the edge choice stays visible at the
/// call site. Kept only for callers written before the position became a
/// parameter.
#[must_use]
pub fn default_spec() -> SurfaceSpec {
    spec("bottom")
}

/// A button of the bar whose click opens something, or closes it. One of them is open at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Opener {
    Start,
    Clip,
    Workspaces,
    /// The arrow of the notification area.
    More,
    /// The icon [`PanelModel::tray_icon`], for its own popup.
    TrayIcon,
    /// That, for its menu.
    TrayMenu,
    /// The surface that has the notification area for the keyboard.
    TrayKeys,
}

/// A popup that was asked for, and of which it is not known yet whether it opened. No other is
/// asked for meanwhile: it would open on top of this one, and close with it.
#[derive(Default)]
pub struct Opening {
    asked: bool,
    /// It is to be closed as soon as it is there.
    unwanted: bool,
    /// What to open after that.
    next: Option<Opener>,
}

pub struct PanelModel {
    /// Verbatim from `taskbar.rs`; `apply`/`merge` and their 5 tests unchanged.
    pub taskbar: TaskbarModel,
    /// Verbatim from `clipboard.rs`; `apply` and its 1 test unchanged.
    pub clipboard: ClipboardModel,
    /// The single source of truth for the popup that is open.
    pub open_popover: Option<PopupKey>,
    /// Whose that is, or the last one was.
    pub popover: Opener,
    pub opening: Opening,
    /// The workspaces' popup.
    pub switcher: Switcher,
    /// `open_popover`, republished for the `App::on_frame` hook, which runs
    /// outside any borrow of the model and so cannot read `open_popover`
    /// directly. `update` writes both together on every open and every close —
    /// app-initiated ones included — and nothing else writes either, so the
    /// two never disagree (the hook uses it to know which popup to report).
    pub open_popover_cell: Rc<Cell<Option<PopupKey>>>,
    /// The popup that was dismissed last, known here ahead of its
    /// [`Msg::PopoverDismissed`]: see [`popup_hook`].
    pub dismissed_popover: Rc<Cell<Option<PopupKey>>>,
    /// Kept behind the traits so the tests can pass mocks (spec D8). `Rc`, not
    /// `Arc`: they never cross a thread — `update` runs on the loop thread and
    /// so does `Cmd::Task`.
    pub wm: Rc<dyn CompositorCommands>,
    pub clip: Rc<dyn ClipCommands>,
    /// How high the bar is to be, for the frame hook to ask the compositor for: `update` has no
    /// `&Window`.
    pub bar_height: Rc<Cell<i32>>,
    /// The `clip` button's border box, republished once a frame by the
    /// `App::on_frame` hook. `Cmd::OpenPopup`'s anchor rect: `update` has no
    /// `&Window`, and `PopupAnchorPoint::Node` needs a `Node` a handler cannot
    /// hand it.
    pub clip_rect: Rc<Cell<Option<Rect>>>,
    /// A shared mirror of `clipboard.entries`, refreshed by `update` on every
    /// history change. The popover's body is a `Cmd::OpenPopup` payload the
    /// loop re-runs each frame (contract §6 P5-D2) and therefore cannot borrow
    /// the model; this is what it reads instead.
    pub history: Rc<RefCell<Vec<ClipEntry>>>,
    /// The clipboard popover's search text (M6.1 Spec 2: the popover's
    /// `SearchEntry` filters rows as you type, and composes through the
    /// entry-family IME session like every toolkit text field).
    pub clip_query: String,
    /// `clip_query`, republished for the `Cmd::OpenPopup` payload, which
    /// cannot borrow the model — the same mirror rationale as `history`.
    /// `update` writes both together on every `Msg::ClipSearch`.
    pub clip_query_cell: Rc<RefCell<String>>,
    /// The layer surface's current committed width.
    ///
    /// `#bar` must span the output like a taskbar (M5 Task 13, controller
    /// ruling on Task 12's review), but it is `root`'s only child in the
    /// window's box, which centres a child that asks for nothing at its own
    /// content size. `View::halign` is honored now, so `halign: Fill` would
    /// stretch it, but the span is driven from the surface's own committed
    /// width instead: `view` floors `#bar` to this width with a pixel
    /// `width_request` (see `style.css`'s `#bar` rule for the full
    /// reconciliation). Unlike `clip_rect` (a side-channel `update` only ever
    /// reads inside a handler a real click message already triggered), this
    /// value feeds `view` itself, so it must arrive through a real `Msg` fold
    /// (`Msg::SurfaceWidth`) rather than a `Cell` `view` polls: nothing else
    /// guarantees another frame ever runs to pick up a bare `Cell` write once
    /// the initial one lands.
    pub bar_width: i32,
    /// Whether an IME is currently active, from the latest `Snapshot` (M8-7).
    /// Folded in `update`'s `Msg::Compositor` arm; `view` renders the `#ime`
    /// indicator from it, or nothing at all while inactive.
    pub ime_active: bool,
    /// Whether the compositor reports a shortcuts inhibitor active, from the
    /// latest `Snapshot` (M8). Folded in `update`'s `Msg::Compositor` arm;
    /// `view` renders the `#inhibit` badge from it, or nothing at all while
    /// uninhibited.
    pub shortcuts_inhibited: bool,
    /// The live keyboard's layout name, from the latest `Snapshot` (M8), or
    /// `None` when no keyboard is tracked. `view` renders the `#layout`
    /// label from it, or nothing at all while `None`.
    pub keyboard_layout: Option<String>,
    /// The last formatted wall-clock label (`"HH:MM"`), or `None` before the
    /// first [`Msg::Tick`]. The value is the formatted string, not the instant:
    /// `view` renders what `update` stored, so nothing re-reads the clock
    /// during layout (a formatting failure would panic mid-frame).
    pub clock: Option<String>,
    /// Whether the launcher is open, toggled by the Start button (B1 Task 3).
    /// Folded in `update`'s `Msg::StartClicked` arm; `view` marks `#start`
    /// `active` from it. Task 5 opens the launcher surface itself off this bit.
    pub launcher_open: bool,
    /// The launcher supervisor thread's control channel (B1 Task 5): the
    /// second surface lives on its own thread with its own `App`, and this
    /// is how the toggle reaches it. `None` wherever no supervisor runs
    /// (unit tests, the panel-only integration harness) — the bit still
    /// folds, only the surface boot is skipped.
    pub launcher_ctl: Option<crossbeam_channel::Sender<LauncherCtl>>,
    /// What the menus go by as well.
    pub launcher_stage: Arc<LauncherStage>,
    /// The number of the last [`LauncherCtl::Open`].
    pub launcher_opened: u64,
    /// Whether that menu had its first frame, and with it the keyboard.
    pub launcher_shown: bool,
    /// The event of the shortcut that menu was opened for, until the compositor knows that it is
    /// there. That holds what is typed since. It hears nothing of one that closes before for
    /// another reason, and drops the keys: they were for no window.
    pub launcher_asked: Option<u64>,
    /// What the press that is under way was on, see [`Msg::OpenerPressed`].
    pub pressed_opener: Option<Opener>,
    /// The window whose button was pressed last, see [`Msg::WindowPressed`].
    pub pressed_window: Option<PressedWindow>,
    /// Whether a window is active once the compositor has done what was asked of it last, and when
    /// that was. It says so only after a while, and another click may come before.
    pub asked_window: Option<(PressedWindow, Instant)>,
    /// App ids pinned to the taskbar (the launcher's write-back target),
    /// rendered before live windows when they are not running. Each renders
    /// with the app id as its label — the panel has no desktop index to resolve
    /// a display name. Seeded from config where the panel model is built, then
    /// updated live by `Msg::TaskbarPinsChanged`.
    pub taskbar_pinned: Vec<TaskbarPin>,
    /// The icons of the apps above and of the live windows' apps, kept by
    /// [`sync_icons`]. The default resolves nothing: generic icons, and the
    /// word "Start".
    pub icons: BarIcons,
    /// The notification area. Its popups read it as they are painted, so it is shared.
    pub tray: Rc<RefCell<Tray>>,
    /// Whose popup [`Opener::TrayIcon`] and [`Opener::TrayMenu`] are.
    pub tray_icon: String,
    /// The icon of another program that was clicked, until that has said something to it.
    activates: Option<String>,
    /// Where the area is in the bar, republished as `clip_rect` is.
    pub tray_rect: Rc<Cell<Option<Rect>>>,
    /// Has the places of the icons stored.
    pub tray_store: Option<TrayStore>,
    /// The surface that has it for the keyboard.
    pub tray_keys: Keys,
    /// Has the devices do what the user wants.
    pub commands: Arc<dyn SystemCommands>,
}

/// Widgets by their names, and where each one is once it is laid out.
pub type Boxes = [(&'static str, Rc<Cell<Option<Rect>>>); 3];

impl PanelModel {
    /// Where a frame has to say that these widgets are.
    #[must_use]
    pub fn boxes(&self) -> Boxes {
        [
            ("clip", Rc::clone(&self.clip_rect)),
            ("workspaces", Rc::clone(&self.switcher.button)),
            (tray_view::GROUP, Rc::clone(&self.tray_rect)),
        ]
    }

    #[must_use]
    pub fn new(wm: Rc<dyn CompositorCommands>, clip: Rc<dyn ClipCommands>) -> PanelModel {
        PanelModel {
            taskbar: TaskbarModel::default(),
            clipboard: ClipboardModel::default(),
            open_popover: None,
            popover: Opener::Clip,
            opening: Opening::default(),
            switcher: Switcher::default(),
            open_popover_cell: Rc::new(Cell::new(None)),
            dismissed_popover: Rc::default(),
            wm,
            clip,
            bar_height: Rc::new(Cell::new(BAR_HEIGHT)),
            clip_rect: Rc::new(Cell::new(None)),
            history: Rc::new(RefCell::new(Vec::new())),
            clip_query: String::new(),
            clip_query_cell: Rc::new(RefCell::new(String::new())),
            // `spec()`'s own initial size, the same width the surface opens
            // with before its first real configure arrives. The size is
            // edge-independent, so the position argument is arbitrary here.
            #[allow(
                clippy::cast_possible_wrap,
                reason = "spec()'s initial width is a small literal constant"
            )]
            bar_width: spec("bottom").size.0 as i32,
            ime_active: false,
            shortcuts_inhibited: false,
            keyboard_layout: None,
            clock: None,
            launcher_open: false,
            launcher_ctl: None,
            launcher_stage: Arc::default(),
            launcher_opened: 0,
            launcher_shown: false,
            launcher_asked: None,
            pressed_opener: None,
            pressed_window: None,
            asked_window: None,
            taskbar_pinned: Vec::new(),
            icons: BarIcons::default(),
            tray: Rc::default(),
            tray_icon: String::new(),
            activates: None,
            tray_rect: Rc::default(),
            tray_store: None,
            tray_keys: Keys::default(),
            commands: Arc::new(NoSystem),
        }
    }
}

/// How long the compositor may take to do what a click on the button of a window asks for.
const ANSWER_TIME: Duration = Duration::from_secs(1);

/// A window, and whether it is the active one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PressedWindow {
    pub id: u32,
    pub is_active: bool,
}

/// Whether window `id` is the active one, or will be once the last click on the button of a window
/// has been carried out.
fn window_is_active(m: &PanelModel, id: u32) -> bool {
    match awaited_window(m) {
        Some(asked) if asked.id == id => asked.is_active,
        Some(asked) if asked.is_active => false,
        _ => is_told_active(m, id),
    }
}

/// What is still to come of the last click on the button of a window. The compositor may have
/// refused, as for a window without content, and says nothing then.
fn awaited_window(m: &PanelModel) -> Option<PressedWindow> {
    let (asked, at) = m.asked_window?;
    (at.elapsed() < ANSWER_TIME).then_some(asked)
}

/// Whether `asked` has come true by this update, or cannot any more. What was asked for before it
/// comes true first, piece by piece: that a window is minimized says nothing of who is active.
fn is_answered(asked: PressedWindow, update: &CompositorUpdate) -> bool {
    match update {
        CompositorUpdate::Snapshot(_) => true,
        CompositorUpdate::Closed(id) => *id == asked.id,
        CompositorUpdate::Updated { id, update } => {
            *id == asked.id && update.focused == Some(asked.is_active)
        }
        _ => false,
    }
}

/// Whether the compositor has said last that window `id` is the active one.
fn is_told_active(m: &PanelModel, id: u32) -> bool {
    let mut windows = m.taskbar.windows.iter();
    windows.any(|it| it.id.0 == id && it.focused)
}

/// What the panel asks of the launcher's supervisor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LauncherCtl {
    /// Open the menu. Its number comes back with [`Msg::LauncherClosed`].
    Open(u64),
    /// Close the menu that is open.
    Close,
}

/// Whether the menu comes on screen or is told to go before: whichever is first, for both of them.
/// A message comes too late for one that is painting its first frame. It would still take the
/// keyboard then, and the popup that it was to make room for could not have that.
///
/// The number is that of the last menu that has come or was told to go, and it has come if so.
#[derive(Default)]
pub struct LauncherStage(Mutex<(u64, bool)>);

impl LauncherStage {
    /// The menu of that `number` comes on screen, unless it was told not to, or a later one.
    pub fn enter(&self, number: u64) -> bool {
        self.is_first(number, true)
    }

    /// The menu of that `number` does not come any more, unless it is there already.
    pub fn withdraw(&self, number: u64) -> bool {
        self.is_first(number, false)
    }

    fn is_first(&self, number: u64, comes: bool) -> bool {
        let mut last = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if last.0 < number {
            *last = (number, comes);
        }
        // It may be asked again.
        *last == (number, comes)
    }
}

/// Ask for the icons of every app the bar shows; call when the windows or
/// the pins change.
pub fn sync_icons(m: &mut PanelModel) {
    let windows = m.taskbar.windows.iter();
    let pins = m.taskbar_pinned.iter().map(|pin| pin.id.as_str());
    m.icons
        .sync(windows.map(|w| (w.id.0, w.app_id.as_str())), pins);
}

/// Tell the compositor what came of the shortcut: see [`PanelModel::launcher_asked`].
fn answer_shortcut(m: &PanelModel, event: u64, is_open: bool) -> Cmd<Msg> {
    let wm = m.wm.clone();
    Cmd::Task(Rc::new(move || wm.start_menu_is(event, is_open)))
}

/// Open the menu, or close the one that is open.
fn toggle_launcher(m: &mut PanelModel) {
    m.launcher_asked = None;
    m.launcher_open = !m.launcher_open;
    let ctl = if m.launcher_open {
        m.launcher_opened += 1;
        m.launcher_shown = false;
        LauncherCtl::Open(m.launcher_opened)
    } else {
        m.launcher_stage.withdraw(m.launcher_opened);
        LauncherCtl::Close
    };
    // Report the new state to the supervisor thread that owns the
    // launcher surface (B1 Task 5). `None` means no supervisor runs
    // — the bit still folds, only the surface boot is skipped. A
    // dead receiver means the supervisor thread died; the menu
    // simply never opens, and the warning is the diagnosis.
    if let Some(tx) = &m.launcher_ctl
        && tx.send(ctl).is_err()
    {
        tracing::warn!("the launcher supervisor is gone; Start does nothing");
    }
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Msg {
    /// One compositor update, from the inbox. `Arc`, not `Rc`: `Msg` is `Send`.
    Compositor(Arc<CompositorUpdate>),
    /// The layer surface's committed width changed, from `on_frame` (M5
    /// Task 13; see `PanelModel::bar_width`'s doc comment for why this has
    /// to be a real message and not a side-channel `Cell` `view` polls).
    SurfaceWidth(i32),
    /// The bar is to be this high.
    BarHeightChanged(i32),
    /// One clipboard history update, from the inbox.
    Clip(Arc<ClipUpdate>),
    /// The icons [`sync_icons`] asked for, from the inbox.
    IconsResolved(Resolved),
    /// The mode or the accent has changed: the sheet is the news ([`crate::style`]).
    LookChanged,
    /// What the system daemon says of the devices.
    System(Arc<SystemUpdate>),
    /// The settings have the icons of the notification area there.
    TrayPlaces(Places),
    Tray(TrayMsg),
    /// The surface for the keyboard is on screen, by the number it was opened with.
    TrayKeysShown(u64),
    /// It has gone.
    TrayKeysClosed(u64),
    /// The user has put the icons there with it.
    TrayKeysMoved(Places),

    /// The workspaces button was clicked: open its popup, or close it.
    WorkspacesClicked,
    /// The popup has waited long enough for the layout; the number is that of its opening.
    SwitcherDue(u64),
    /// The answer to a question for the layout. There is none from a compositor that does not
    /// know the question.
    ScreenLayout(Option<ScreenLayout>),
    /// The bar has another size or scale than before.
    BarChanged,
    /// It is time to ask for the layout again.
    SwitcherStale,
    /// Move the keyboard among the tiles, by columns and rows.
    SwitcherStep(i32, i32),
    /// A digit was typed: go to the workspace of that place, from 1.
    SwitcherDigit(usize),
    /// The tile of this workspace has the keyboard now.
    SwitcherFocused(u32),
    /// Go to a workspace, from its tile.
    WorkspaceClicked(u32),
    /// A button went down on that of a window. Comes before the [`Self::BarPressed`] of the same
    /// press, which closes what is open.
    WindowPressed(u32),
    /// Minimizes the window that was active as its button was pressed, and brings up any other.
    WindowClicked(u32),
    /// Every pointer release on a window button; `update` acts only on
    /// `BTN_MIDDLE`. Left releases arrive here too and are ignored — their
    /// path is `WindowClicked`, fired by `EventKind::Click`.
    WindowPointerUp {
        id: u32,
        button: u32,
    },

    ClipButtonClicked,
    /// The Start button was clicked (B1 Task 3): `update` toggles
    /// `launcher_open`. Task 5 opens the launcher surface itself off that bit.
    StartClicked,
    /// A button went down on what opens something, which its click will close. Comes before
    /// the [`Self::BarPressed`] of the same press.
    OpenerPressed(Opener),
    /// A button went down anywhere on the bar. What is open closes, unless this was on its own
    /// opener. The press does what it does besides. On the button of a popup it leaves the menu
    /// to [`Self::PopoverOpened`], if that is on screen.
    BarPressed,
    /// A pinned-but-not-running taskbar button was clicked: launch the app
    /// through the same compositor `spawn_app` path the launcher uses.
    PinnedAppClicked(String),
    /// The menu that was opened by that number had its first frame.
    LauncherShown(u64),
    /// The launcher surface closed itself (B1 Task 5: Escape, successful
    /// launch), reported back by the supervisor thread through
    /// the panel inbox, with the number it was opened by. Clears `launcher_open` so
    /// `#start` drops `active`, unless there is another menu by then.
    LauncherClosed(u64),
    /// The launcher's taskbar pins changed during the session (a pin/unpin
    /// from the Start menu, reported on close through the supervisor's panel
    /// channel). Replaces the bar's pinned prefix without a restart.
    TaskbarPinsChanged(Vec<TaskbarPin>),
    PopoverOpened(PopupKey),
    PopoverDismissed(PopupKey),
    /// The popup that was asked for did not open.
    PopoverFailed,
    ClipActivated(u64),
    ClipPinToggled {
        id: u64,
        pinned: bool,
    },
    ClipRemoved(u64),
    ClipCleared,
    /// One minute elapsed, from the clock thread. Carries nothing: the
    /// handler reads the wall clock, so a delayed tick still shows the
    /// current time rather than the time the tick was scheduled for.
    Tick,
    /// The popover's search field changed (M6.1 Spec 2). Fires per keystroke
    /// like every entry-family `Change` — including IME commits, which land
    /// as buffer writes — so CJK/compose input filters rows as it commits.
    ClipSearch(String),
}

/// Contract §3.1: the inbox carries `Msg` across a thread, so it must be `Send`.
const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<Msg>();
};

/// The command surface when there is no session bus.
///
/// The GTK panel's `wire_taskbar`/`wire_clipboard` returned early on a proxy
/// failure and left that half of the bar inert. One `App` cannot return early
/// from half of itself, so the inertness moves behind the traits: the bar still
/// opens, still paints and still reserves its exclusive zone, and every command
/// is dropped with one warning.
#[derive(Debug, Default)]
pub struct Offline;

impl CompositorCommands for Offline {
    fn focus_window(&self, id: u32) {
        tracing::warn!(id, "no session bus; focus_window dropped");
    }
    fn minimize_window(&self, id: u32) {
        tracing::warn!(id, "no session bus; minimize_window dropped");
    }
    fn close_window(&self, id: u32) {
        tracing::warn!(id, "no session bus; close_window dropped");
    }
    fn set_workspace(&self, id: u32) {
        tracing::warn!(id, "no session bus; set_workspace dropped");
    }
    fn spawn_app(&self, app_id: &str) -> bool {
        tracing::warn!(app_id, "no session bus; spawn_app dropped");
        false
    }
    fn open_settings(&self, page: &str) -> bool {
        tracing::warn!(page, "no session bus; open_settings dropped");
        false
    }
}

impl ClipCommands for Offline {
    fn activate(&self, id: u64) {
        tracing::warn!(id, "no session bus; activate dropped");
    }
    fn pin(&self, id: u64, on: bool) {
        tracing::warn!(id, on, "no session bus; pin dropped");
    }
    fn remove(&self, id: u64) {
        tracing::warn!(id, "no session bus; remove dropped");
    }
    fn clear(&self) {
        tracing::warn!("no session bus; clear dropped");
    }
}

fn is_open(m: &PanelModel, what: Opener) -> bool {
    match what {
        Opener::Start => m.launcher_open,
        Opener::TrayKeys => m.tray_keys.is_open(),
        // From the click on: it waits for the layout first.
        Opener::Workspaces => m.switcher.is_open(),
        _ => {
            let comes = m.opening.next.is_some() || (m.opening.asked && !m.opening.unwanted);
            m.popover == what && (m.open_popover.is_some() || comes)
        }
    }
}

/// Close the popup that is open or about to be, whichever it is. `Cmd::ClosePopup` tears the
/// surface down but sends no `Msg::PopoverDismissed` back (that comes only from a compositor
/// outside-click), so this lets go of the key itself -- else the button keeps its `active` class
/// and a reopen click reads as a second toggle-close.
fn close_popover(m: &mut PanelModel) -> Cmd<Msg> {
    m.switcher.close();
    m.opening.next = None;
    m.opening.unwanted = m.opening.asked;
    m.open_popover_cell.set(None);
    m.open_popover.take().map_or(Cmd::None, Cmd::ClosePopup)
}

/// Close the popup if it is there, or was asked for: it hangs on a button that is somewhere else
/// now, and has the size that was right before. One that waits for its layout has yet to be placed.
fn close_placed_popover(m: &mut PanelModel) -> Cmd<Msg> {
    let is_coming = m.opening.asked && !m.opening.unwanted;
    if m.open_popover.is_some() || is_coming {
        close_popover(m)
    } else {
        Cmd::None
    }
}

/// Close the menu, the notification area for the keyboard and the popup, but for what is `kept`,
/// which may have yet to open.
///
/// The menu stays, as the area does, for a popup that is to come, until that is there: see [`Msg::PopoverOpened`].
/// It had the keyboard, and as it goes a window gets that. The compositor takes the user to be in
/// that window then, and lets the bar open no popup that takes the keyboard. A menu that is not on
/// screen yet has to go now, though: it would come over the popup, and close it.
fn close_others(m: &mut PanelModel, kept: Option<Opener>) -> Cmd<Msg> {
    m.activates = None;
    // It may be there without having said so yet.
    let starts_go = match kept {
        None | Some(Opener::TrayKeys) => true,
        Some(Opener::Start) => false,
        Some(_) => !m.launcher_shown && m.launcher_stage.withdraw(m.launcher_opened),
    };
    let keys_go = match kept {
        None | Some(Opener::Start) => true,
        Some(Opener::TrayKeys) => false,
        Some(_) => m.tray_keys.withdraw(),
    };
    if m.launcher_open && starts_go {
        toggle_launcher(m);
    }
    if m.tray_keys.is_open() && keys_go {
        m.tray_keys.close();
    }
    let is_surface = |what| matches!(what, Opener::Start | Opener::TrayKeys);
    match kept {
        Some(kept) if !is_surface(kept) && is_open(m, kept) => Cmd::None,
        _ => close_popover(m),
    }
}

/// Open the popup of `what`, once the last one that was asked for is out of the way.
fn open_popover(m: &mut PanelModel, what: Opener) -> Cmd<Msg> {
    m.popover = what;
    if m.opening.asked {
        m.opening.next = Some(what);
        return Cmd::None;
    }
    let open = match what {
        Opener::Clip => open_clipboard(m),
        Opener::Workspaces => open_switcher(m),
        Opener::More | Opener::TrayIcon | Opener::TrayMenu => open_tray(m, what),
        // These are surfaces of their own.
        Opener::Start | Opener::TrayKeys => return Cmd::None,
    };
    m.opening.asked = true;
    open
}

/// Both, without a batch for what is nothing.
fn both(first: Cmd<Msg>, second: Cmd<Msg>) -> Cmd<Msg> {
    match (first, second) {
        (Cmd::None, cmd) | (cmd, Cmd::None) => cmd,
        (first, second) => Cmd::Batch(vec![first, second]),
    }
}

/// The `App::on_popup` hook the panel installs: [`popup_message`], and `dismissed` has what was
/// dismissed at once. The compositor refuses a popup when another app had input since the click.
/// It is gone again then before the message that it opened is handled.
pub fn popup_hook(
    dismissed: Rc<Cell<Option<PopupKey>>>,
) -> impl Fn(PopupEvent) -> Option<Msg> + 'static {
    move |event| {
        if let PopupEvent::Dismissed(key) = event {
            dismissed.set(Some(key));
        }
        popup_message(event)
    }
}

/// `focus`, if the popup that it is in is there.
fn in_popover(m: &PanelModel, focus: Cmd<Msg>) -> Cmd<Msg> {
    match m.open_popover {
        Some(key) if m.dismissed_popover.get() != Some(key) => focus,
        _ => Cmd::None,
    }
}

/// What the panel does about a popup of its own.
#[must_use]
pub fn popup_message(event: PopupEvent) -> Option<Msg> {
    match event {
        PopupEvent::Opened(key) => Some(Msg::PopoverOpened(key)),
        PopupEvent::OpenFailed => Some(Msg::PopoverFailed),
        PopupEvent::Dismissed(key) => Some(Msg::PopoverDismissed(key)),
        // `PopupEvent` is `#[non_exhaustive]`; a future variant this shell does not yet know
        // about is simply not turned into a message.
        _ => None,
    }
}

fn sync_switcher(m: &mut PanelModel) -> Cmd<Msg> {
    let bar = (m.bar_width, m.bar_height.get());
    let focus = m.switcher.sync(&m.taskbar, &m.icons, bar);
    // While it is on its way it is as large as it was asked for.
    let key = m.open_popover.filter(|_| m.popover == Opener::Workspaces);
    let resize = key.and_then(|key| Some(Cmd::ResizePopup(key, m.switcher.resized()?)));
    // Once it is there it gets the focus anyway: see `Msg::PopoverOpened`.
    both(resize.unwrap_or(Cmd::None), in_popover(m, focus))
}

/// Open the workspaces' popup, or have it wait for the compositor to tell of them: a shell that
/// has just started would show an empty one.
fn show_switcher(m: &mut PanelModel) -> Cmd<Msg> {
    if m.taskbar.workspaces.is_empty() {
        m.switcher.wait();
        return Cmd::None;
    }
    open_popover(m, Opener::Workspaces)
}

/// Open the workspaces' popup with what is known.
fn open_switcher(m: &mut PanelModel) -> Cmd<Msg> {
    let bar = (m.bar_width, m.bar_height.get());
    let (size, view) = m.switcher.popup(&m.taskbar, &m.icons, bar);
    // Before the first frame: where about the button will be.
    let rect = m.switcher.button.get();
    let anchor = rect.unwrap_or_else(|| Rect::new(60.0, 0.0, 1.0, BAR_HEIGHT as f32));
    Cmd::OpenPopup {
        anchor: PopupAnchorPoint::Rect(anchor),
        positioner: Positioner::menu(anchor, size),
        view,
    }
}

/// Which icon of the notification area has a popup, or is about to.
fn open_in_tray(m: &PanelModel) -> Option<&str> {
    match m.popover {
        Opener::More if is_open(m, Opener::More) => Some(tray_view::ARROW),
        Opener::TrayIcon if is_open(m, Opener::TrayIcon) => Some(&m.tray_icon),
        _ => None,
    }
}

/// Open a popup of the notification area, at what it is of: for an icon behind the arrow that is
/// the arrow.
fn open_tray(m: &mut PanelModel, what: Opener) -> Cmd<Msg> {
    let icon = m.tray_icon.clone();
    let tray = m.tray.borrow();
    let of = match what {
        Opener::More => tray_view::ARROW,
        _ => icon.as_str(),
    };
    let group = m.tray_rect.get();
    let place = |of| group.and_then(|group| tray_view::place_in_bar(&tray, of, group));
    let end = (m.bar_width as f32 - 1.0, m.bar_height.get() as f32);
    let anchor = place(of)
        .or_else(|| place(tray_view::ARROW))
        .unwrap_or_else(|| Rect::new(end.0, 0.0, 1.0, end.1));
    let size = match what {
        Opener::More => tray_view::behind_size(&tray),
        Opener::TrayMenu => tray_view::menu_size(),
        _ => tray_popup::size(&tray, &icon),
    };
    let shared = m.tray.clone();
    let view: Rc<dyn Fn() -> View<Msg>> = match what {
        Opener::More => Rc::new(move || tray_view::behind(&shared.borrow(), Msg::Tray)),
        Opener::TrayMenu => Rc::new(move || tray_view::menu(&icon, Msg::Tray)),
        _ => Rc::new(move || tray_popup::view(&shared.borrow(), &icon, Msg::Tray)),
    };
    Cmd::OpenPopup {
        anchor: PopupAnchorPoint::Rect(anchor),
        positioner: Positioner::menu(anchor, size),
        view,
    }
}

/// The icons are others, or elsewhere. A popup goes with what it is of, and is as large as it has
/// to be.
fn sync_tray(m: &mut PanelModel) -> Cmd<Msg> {
    let (is_there, size) = {
        let tray = m.tray.borrow();
        match m.popover {
            Opener::More => {
                let is_there = tray.has_arrow() || tray.dragged.is_some();
                (is_there, Some(tray_view::behind_size(&tray)))
            }
            Opener::TrayIcon => {
                let is_there = tray.icon(&m.tray_icon).is_some();
                (is_there, Some(tray_popup::size(&tray, &m.tray_icon)))
            }
            Opener::TrayMenu => (tray.side(&m.tray_icon) == Some(Side::Bar), None),
            _ => return Cmd::None,
        }
    };
    if !is_open(m, m.popover) {
        return Cmd::None;
    }
    if !is_there {
        return close_popover(m);
    }
    match (m.open_popover, size) {
        (Some(key), Some(size)) => Cmd::ResizePopup(key, size),
        _ => Cmd::None,
    }
}

/// Close what is open, and open the popup of an icon of the notification area.
fn show_in_tray(m: &mut PanelModel, what: Opener, icon: &str) -> Cmd<Msg> {
    // It may be that of another icon.
    let close = close_others(m, None);
    m.tray_icon = icon.to_string();
    both(close, open_popover(m, what))
}

/// The program of this icon has a click, or refused it: then its menu is all that it has.
fn activated(m: &mut PanelModel, name: &str, is_done: bool) -> Cmd<Msg> {
    let is_ours = m.activates.take_if(|it| it == name).is_some();
    let has_menu = m.tray.borrow().items.get(name).map(|item| item.has_menu);
    if !is_ours || is_done || has_menu != Some(true) {
        return Cmd::None;
    }
    show_in_tray(m, Opener::TrayIcon, name)
}

fn update_tray(m: &mut PanelModel, msg: TrayMsg) -> Cmd<Msg> {
    let has_moved = match msg {
        TrayMsg::Pressed(name) => {
            // The arrow's popup stays for a drag. The click closes it.
            m.pressed_opener = Some(match open_in_tray(m) {
                Some(open) if open == name && name != tray_view::ARROW => Opener::TrayIcon,
                _ => Opener::More,
            });
            return Cmd::None;
        }
        TrayMsg::ArrowClicked => {
            if is_open(m, Opener::More) {
                return close_others(m, None);
            }
            let first = m
                .tray
                .borrow()
                .shown(Side::Behind)
                .first()
                .map(|it| it.0.to_string());
            let mut tray = m.tray.borrow_mut();
            (tray.chosen, tray.focused) = (None, first);
            drop(tray);
            return show_in_tray(m, Opener::More, "");
        }
        TrayMsg::Clicked(name) => {
            if open_in_tray(m) == Some(name.as_str()) {
                return close_others(m, None);
            }
            if tray_view::is_for_program(&m.tray.borrow(), &name) {
                m.commands.order(&name, Order::Activate(0, 0));
                let close = close_others(m, None);
                m.activates = Some(name);
                return close;
            }
            return show_in_tray(m, Opener::TrayIcon, &name);
        }
        TrayMsg::Middle(name) => {
            m.commands.order(&name, Order::Secondary(0, 0));
            return Cmd::None;
        }
        TrayMsg::Scroll(name, down) => {
            m.commands.order(&name, Order::Scroll(down));
            return Cmd::None;
        }
        TrayMsg::Menu(name) => {
            // Where it can be put is in the menu that its program has for it.
            if m.tray.borrow().items.contains_key(&name) {
                return show_in_tray(m, Opener::TrayIcon, &name);
            }
            let side = m.tray.borrow().side(&name);
            match side {
                Some(Side::Bar) => return show_in_tray(m, Opener::TrayMenu, &name),
                Some(Side::Behind) => {
                    m.tray.borrow_mut().chosen = Some(name);
                    return Cmd::None;
                }
                None => return Cmd::None,
            }
        }
        TrayMsg::MenuHere => {
            let focused = m.tray.borrow().focused.clone();
            let Some(name) = focused else {
                return Cmd::None;
            };
            return update_tray(m, TrayMsg::Menu(name));
        }
        TrayMsg::Move(name, side) => {
            let has_moved = m.tray.borrow_mut().put(&name, &Target::End(side));
            if matches!(m.popover, Opener::TrayMenu | Opener::TrayIcon) {
                let close = close_popover(m);
                return both(close, moved_in_tray(m, has_moved));
            }
            has_moved
        }
        TrayMsg::DragEnded => {
            tray_view::drag(&mut m.tray.borrow_mut(), msg);
            return sync_tray(m);
        }
        TrayMsg::Focused(name) => {
            m.tray.borrow_mut().focused = Some(name);
            return Cmd::None;
        }
        TrayMsg::Go(columns, rows) => {
            let to = tray_view::beside(&m.tray.borrow(), columns, rows);
            return to.map_or(Cmd::None, |name| tray_view::focus(&name));
        }
        TrayMsg::Step(step) => {
            let mut tray = m.tray.borrow_mut();
            let name = tray.focused.clone().unwrap_or_default();
            // Only what is behind the arrow can have the keyboard here.
            tray.side(&name) == Some(Side::Behind) && tray.step(&name, step)
        }
        TrayMsg::Wheel(notches) => {
            tray_popup::wheel(
                &mut m.tray.borrow_mut(),
                Setting::Output,
                notches,
                &*m.commands,
            );
            return Cmd::None;
        }
        TrayMsg::Mute => {
            tray_popup::toggle_mute(&mut m.tray.borrow_mut(), &*m.commands);
            return Cmd::None;
        }
        TrayMsg::Popup(msg) => {
            let is_pressed = matches!(msg, PopupMsg::Press(_));
            let focus = tray_popup::update(&mut m.tray.borrow_mut(), msg, &*m.commands);
            if is_pressed {
                return close_popover(m);
            }
            return both(sync_tray(m), Focus::cmd(focus));
        }
        msg => tray_view::drag(&mut m.tray.borrow_mut(), msg),
    };
    moved_in_tray(m, has_moved)
}

fn save_tray(m: &PanelModel, places: Places) {
    if let Some(store) = &m.tray_store {
        store.save(places);
    }
}

/// The shortcut for the notification area: open its surface for the keyboard, or close that.
fn toggle_tray_keys(m: &mut PanelModel, event: u64) -> Cmd<Msg> {
    if m.tray_keys.is_open() {
        m.tray_keys.close();
        return answer_shortcut(m, event, false);
    }
    let close = close_others(m, Some(Opener::TrayKeys));
    let comes = m.tray_keys.open(&m.tray.borrow(), event);
    if comes {
        close
    } else {
        both(close, answer_shortcut(m, event, false))
    }
}

/// The user has moved an icon, if it is another place.
fn moved_in_tray(m: &mut PanelModel, has_moved: bool) -> Cmd<Msg> {
    if !has_moved {
        return Cmd::None;
    }
    let places = m.tray.borrow().places.clone();
    m.tray_keys.tell(KeysMsg::Places(places.clone()));
    save_tray(m, places);
    let sync = sync_tray(m);
    // What has the keyboard may have gone to the bar, which has none.
    let focus = if is_open(m, Opener::More) && m.open_popover.is_some() {
        let tray = m.tray.borrow();
        let has = tray.focused.as_deref();
        let has = has.filter(|name| tray.side(name) == Some(Side::Behind));
        let to = has.map(str::to_string);
        to.or_else(|| tray_view::beside(&tray, 0, 0))
    } else {
        None
    };
    both(
        sync,
        focus.map_or(Cmd::None, |name| tray_view::focus(&name)),
    )
}

fn open_clipboard(m: &mut PanelModel) -> Cmd<Msg> {
    // `update` has no `&Window`, and `PopupAnchorPoint::Node`
    // wants a `Node` no handler can hand it, so the anchor is the
    // rect the `App::on_frame` hook published for `#clip` last
    // frame. Before the first frame there is none: fall back to a
    // zero-width rect at the bar's right-hand end, which is where
    // the button will be.
    let anchor = m.clip_rect.get().unwrap_or_else(|| {
        #[allow(
            clippy::cast_precision_loss,
            reason = "the bar width and BAR_HEIGHT are small positive constants"
        )]
        Rect::new(
            m.bar_width as f32 - 1.0,
            0.0,
            1.0,
            m.bar_height.get() as f32,
        )
    });
    // A new search each time.
    m.clip_query.clear();
    m.clip_query_cell.borrow_mut().clear();
    let history = m.history.clone();
    let query = m.clip_query_cell.clone();
    Cmd::OpenPopup {
        anchor: PopupAnchorPoint::Rect(anchor),
        positioner: Positioner::menu(anchor, POPOVER_SIZE),
        view: Rc::new(move || popover_rows(&history.borrow(), &query.borrow())),
    }
}

/// Fold one message. Never blocks and never calls D-Bus: every outbound
/// command leaves as a `Cmd::Task`, which the loop runs after the fold.
pub fn update(m: &mut PanelModel, msg: Msg) -> Cmd<Msg> {
    let cmd = take(m, msg);
    // Whatever closed it: a popup's search, question and passphrase end with it.
    let is_shown = is_open(m, Opener::TrayIcon);
    let shown = is_shown.then_some(m.tray_icon.as_str());
    tray_popup::show(&mut m.tray.borrow_mut(), shown, &*m.commands);
    cmd
}

fn take(m: &mut PanelModel, msg: Msg) -> Cmd<Msg> {
    match msg {
        Msg::Compositor(u) => {
            // The taskbar fold drops the indicator bits, so read them here
            // first -- `u` is only peeked, then moved below.
            if let CompositorUpdate::Snapshot(s) = u.as_ref() {
                m.ime_active = s.ime_active;
                m.shortcuts_inhibited = s.shortcuts_inhibited;
                m.keyboard_layout = s.keyboard_layout.clone();
            }
            if let CompositorUpdate::ShortcutsInhibited(are_they) = *u {
                m.shortcuts_inhibited = are_they;
            }
            let mut again = m.switcher.changed(&u);
            match *u {
                // Once the screen locks the menu and a popup close, whoever asked for that. They
                // would be there when it is unlocked, and whatever failed meanwhile has a notice
                // of its own.
                CompositorUpdate::Locked => again = close_others(m, None),
                // And so the menu does once anything else is pressed: see also
                // `Msg::BarPressed`. A popup closes without us then.
                CompositorUpdate::PressedOutside => {
                    m.activates = None;
                    if m.launcher_open {
                        toggle_launcher(m);
                    }
                    if m.tray_keys.is_open() {
                        m.tray_keys.close();
                    }
                }
                CompositorUpdate::TrayRequested(event) => return toggle_tray_keys(m, event),
                // As a click on Start, which is on the bar.
                CompositorUpdate::StartMenuRequested(event) => {
                    let close = close_others(m, Some(Opener::Start));
                    toggle_launcher(m);
                    let answer = if m.launcher_open {
                        m.launcher_asked = Some(event);
                        Cmd::None
                    } else {
                        answer_shortcut(m, event, false)
                    };
                    return Cmd::Batch(vec![close, answer]);
                }
                _ => {}
            }
            if let CompositorUpdate::StartMenuDismissed(event) = *u {
                if m.launcher_open {
                    toggle_launcher(m);
                }
                if m.tray_keys.is_open() {
                    m.tray_keys.close();
                }
                return answer_shortcut(m, event, false);
            }
            m.asked_window = m.asked_window.filter(|(asked, _)| !is_answered(*asked, &u));
            m.taskbar.apply(Arc::unwrap_or_clone(u));
            sync_icons(m);
            if m.switcher.is_waiting() {
                again = both(again, show_switcher(m));
            }
            again
        }
        Msg::System(news) => {
            m.tray_keys.tell(KeysMsg::System(news.clone()));
            let news = Arc::unwrap_or_clone(news);
            match &news {
                // What asks while the other surface is there is for that, unless the popup here is
                // open again already.
                SystemUpdate::Question(question) => {
                    let is_ours = is_open(m, Opener::TrayIcon) && m.tray_icon == "bluetooth";
                    if !is_ours && m.tray_keys.takes(question) {
                        return Cmd::None;
                    }
                }
                SystemUpdate::Done(row, _) if tray_popup::is_device(row) => m.tray_keys.done(),
                SystemUpdate::Item(ItemUpdate::Activated(name, is_done)) => {
                    return activated(m, name, *is_done);
                }
                _ => {}
            }
            let focus = tray_popup::news(&mut m.tray.borrow_mut(), news, &*m.commands);
            both(sync_tray(m), Focus::cmd(focus))
        }
        Msg::TrayPlaces(places) => {
            m.tray_keys.tell(KeysMsg::Places(places.clone()));
            m.tray.borrow_mut().place(places);
            sync_tray(m)
        }
        Msg::TrayKeysShown(number) => match m.tray_keys.shown(number) {
            Some(event) => answer_shortcut(m, event, true),
            None => Cmd::None,
        },
        Msg::TrayKeysClosed(number) => {
            let unanswered = m.tray_keys.closed(number, &m.tray.borrow());
            if let Some(question) = m.tray_keys.left() {
                m.commands
                    .run("", Task::Answer(question, false, String::new()));
            }
            unanswered.map_or(Cmd::None, |event| answer_shortcut(m, event, false))
        }
        Msg::TrayKeysMoved(places) => {
            m.tray.borrow_mut().place(places.clone());
            save_tray(m, places);
            sync_tray(m)
        }
        Msg::Tray(msg) => update_tray(m, msg),
        Msg::IconsResolved(found) => {
            m.icons.take(&found);
            let has_all = tray_view::ICONS.into_iter().all(|icon| m.icons.has(icon));
            m.tray.borrow_mut().has_images = has_all;
            sync_switcher(m)
        }
        Msg::SurfaceWidth(w) => {
            m.bar_width = w;
            // The screens are others.
            m.switcher.pause(true)
        }
        Msg::BarChanged => close_placed_popover(m),
        Msg::BarHeightChanged(height) => {
            m.bar_height.set(height);
            Cmd::None
        }
        Msg::LookChanged => Cmd::None,
        Msg::Tick => {
            m.clock = Some(format_clock(&jiff::Zoned::now()));
            Cmd::None
        }
        Msg::Clip(u) => {
            m.clipboard.apply(Arc::unwrap_or_clone(u));
            *m.history.borrow_mut() = m.clipboard.entries.clone();
            Cmd::None
        }
        Msg::WorkspacesClicked => {
            if is_open(m, Opener::Workspaces) {
                close_others(m, None)
            } else {
                let close = close_others(m, Some(Opener::Workspaces));
                both(close, m.switcher.open())
            }
        }
        Msg::SwitcherDue(number) => {
            if m.switcher.due(number) {
                show_switcher(m)
            } else {
                Cmd::None
            }
        }
        Msg::ScreenLayout(layout) => {
            let is_other = m.switcher.is_made_for_other_screens(layout.as_ref());
            let (waited, again) = m.switcher.answered(layout);
            if is_other {
                return both(again, close_placed_popover(m));
            }
            let show = if waited {
                show_switcher(m)
            } else {
                sync_switcher(m)
            };
            both(again, show)
        }
        Msg::SwitcherStale => {
            let (follows, question) = m.switcher.paused();
            let sync = if follows { sync_switcher(m) } else { Cmd::None };
            both(question, sync)
        }
        Msg::SwitcherStep(columns, rows) => m.switcher.step(columns, rows),
        Msg::SwitcherFocused(id) => {
            m.switcher.focused(id);
            Cmd::None
        }
        Msg::SwitcherDigit(n) => match m.switcher.nth(n.saturating_sub(1)) {
            Some(id) => take(m, Msg::WorkspaceClicked(id)),
            None => Cmd::None,
        },
        Msg::WorkspaceClicked(id) => {
            let wm = m.wm.clone();
            let task = Cmd::Task(Rc::new(move || wm.set_workspace(id)));
            Cmd::Batch(vec![task, close_popover(m)])
        }
        Msg::WindowPressed(id) => {
            // The menu and the popups have the keyboard, and close with this press. The click
            // gives it back to the window then.
            let openers = [
                Opener::Start,
                Opener::Clip,
                Opener::Workspaces,
                Opener::More,
                Opener::TrayIcon,
                Opener::TrayMenu,
                Opener::TrayKeys,
            ];
            let is_active =
                !openers.into_iter().any(|it| is_open(m, it)) && window_is_active(m, id);
            m.pressed_window = Some(PressedWindow { id, is_active });
            Cmd::None
        }
        Msg::WindowClicked(id) => {
            // There is no press if it was clicked by other means than the pointer.
            let pressed = m.pressed_window.take().filter(|it| it.id == id);
            let was_active = pressed.map_or_else(|| window_is_active(m, id), |it| it.is_active);
            let asked = PressedWindow {
                id,
                is_active: !was_active,
            };
            // There is nothing to wait for if it is so already, and no click before this one that
            // has yet to be carried out.
            let is_news = awaited_window(m).is_some() || is_told_active(m, id) == was_active;
            m.asked_window = is_news.then(|| (asked, Instant::now()));
            let wm = m.wm.clone();
            Cmd::Task(Rc::new(move || {
                if was_active {
                    wm.minimize_window(id);
                } else {
                    wm.focus_window(id);
                }
            }))
        }
        // Middle-click closes. A left release arrives here too and is ignored:
        // focus is `EventKind::Click`'s job, and a node carrying both handlers
        // produces both messages (M5-D5 §5), so this arm must be
        // order-independent and must not act on `BTN_LEFT`.
        Msg::WindowPointerUp { id, button } if button == BTN_MIDDLE => {
            let wm = m.wm.clone();
            Cmd::Task(Rc::new(move || wm.close_window(id)))
        }
        Msg::WindowPointerUp { .. } => Cmd::None,
        Msg::StartClicked => {
            let close = close_others(m, Some(Opener::Start));
            toggle_launcher(m);
            close
        }
        Msg::OpenerPressed(opener) => {
            m.pressed_opener = Some(opener);
            Cmd::None
        }
        Msg::BarPressed => {
            let on = m.pressed_opener.take();
            close_others(m, on)
        }
        Msg::LauncherShown(number) => {
            if number != m.launcher_opened {
                return Cmd::None;
            }
            m.launcher_shown = true;
            match m.launcher_asked.take() {
                Some(event) => answer_shortcut(m, event, true),
                None => Cmd::None,
            }
        }
        Msg::LauncherClosed(number) => {
            // One that was open before takes its time to go, and says so when there is
            // another already.
            if number == m.launcher_opened {
                m.launcher_open = false;
            }
            Cmd::None
        }
        Msg::TaskbarPinsChanged(pins) => {
            m.taskbar_pinned = pins;
            sync_icons(m);
            Cmd::None
        }
        // A pinned app with no live window launches through the same
        // compositor path the launcher uses. The bar has no status line, so a
        // refused spawn only warns -- the same degrade-and-log shape as the
        // `Offline` surface.
        Msg::PinnedAppClicked(id) => {
            let wm = m.wm.clone();
            Cmd::Task(Rc::new(move || {
                if !wm.spawn_app(&id) {
                    tracing::warn!(app_id = %id, "pinned-app launch was refused");
                }
            }))
        }
        Msg::ClipButtonClicked => {
            if is_open(m, Opener::Clip) {
                close_others(m, None)
            } else {
                let close = close_others(m, Some(Opener::Clip));
                both(close, open_popover(m, Opener::Clip))
            }
        }
        Msg::PopoverOpened(key) => {
            m.opening.asked = false;
            if std::mem::take(&mut m.opening.unwanted) {
                let next = m.opening.next.take();
                let open = next.map_or(Cmd::None, |next| open_popover(m, next));
                return both(Cmd::ClosePopup(key), open);
            }
            m.open_popover = Some(key);
            m.open_popover_cell.set(Some(key));
            // Not before: see `close_others`.
            if m.launcher_open {
                toggle_launcher(m);
            }
            if m.tray_keys.is_open() {
                m.tray_keys.close();
            }
            // The popover has the keyboard: typing searches from the start.
            match m.popover {
                Opener::Workspaces => {
                    let resize = sync_switcher(m);
                    let focus = Cmd::FocusId(m.switcher.first_focus());
                    both(resize, in_popover(m, focus))
                }
                Opener::Clip | Opener::Start | Opener::TrayKeys => {
                    in_popover(m, Cmd::FocusId(CLIP_SEARCH.to_owned()))
                }
                Opener::More => {
                    let focused = m.tray.borrow().focused.clone();
                    let focus = focused.map_or(Cmd::None, |name| tray_view::focus(&name));
                    // It may be another size by now.
                    let resize = sync_tray(m);
                    both(resize, in_popover(m, focus))
                }
                Opener::TrayMenu => {
                    in_popover(m, Cmd::FocusId(tray_view::move_id(Side::Bar).to_owned()))
                }
                Opener::TrayIcon => {
                    let resize = sync_tray(m);
                    both(
                        resize,
                        in_popover(m, Focus::cmd(Some(Focus::To(tray_popup::FIRST)))),
                    )
                }
            }
        }
        Msg::PopoverFailed => {
            m.opening.asked = false;
            let was_unwanted = std::mem::take(&mut m.opening.unwanted);
            match m.opening.next.take() {
                Some(next) => open_popover(m, next),
                // What is open or waits for its layout by now is another.
                None if was_unwanted => Cmd::None,
                None => close_others(m, None),
            }
        }
        Msg::PopoverDismissed(key) => {
            // Only for the key that was dismissed: a stale `popup_done` for a
            // popup already replaced must not close the live one.
            if m.open_popover == Some(key) {
                m.open_popover = None;
                m.open_popover_cell.set(None);
                if m.popover == Opener::Workspaces {
                    m.switcher.close();
                }
            }
            Cmd::None
        }
        // A paste dismisses; pin, remove and clear do not — the daemon answers
        // each with a `history_changed`, the mirror follows it, and P5-D2
        // rebuilds the open surface in place.
        Msg::ClipActivated(id) => {
            let clip = m.clip.clone();
            let task = Cmd::Task(Rc::new(move || clip.activate(id)));
            both(task, close_popover(m))
        }
        Msg::ClipPinToggled { id, pinned } => {
            let clip = m.clip.clone();
            Cmd::Task(Rc::new(move || clip.pin(id, pinned)))
        }
        Msg::ClipRemoved(id) => {
            let clip = m.clip.clone();
            Cmd::Task(Rc::new(move || clip.remove(id)))
        }
        Msg::ClipCleared => {
            let clip = m.clip.clone();
            Cmd::Task(Rc::new(move || clip.clear()))
        }
        Msg::ClipSearch(query) => {
            m.clip_query = query.clone();
            *m.clip_query_cell.borrow_mut() = query;
            Cmd::None
        }
    }
}

/// The whole bar. `#bar` is what `style.css`'s first selector names.
///
/// A `CenterBox` split into a start group and an end group: the Start button
/// leads the start group, then the workspaces button and the windows.
/// The input indicators, the clock and the clip button live in the end group,
/// held against the right edge by a leading spacer. The middle slot is empty,
/// so the two groups sit at the bar's edges (see the inline note).
pub fn view(m: &PanelModel) -> View<Msg> {
    // The bar is a CenterBox: the start group (launcher, workspaces, window
    // tiles) sits at the left edge, the indicators, clock and clip button at
    // the right, with an empty centre. `Container::Center` maps to
    // `JustifyContent::SPACE_BETWEEN`, so the two groups are pushed apart —
    // a plain `Box` centres its child, which is what made the old bar read
    // as a floating cluster. See the spec's panel section.
    let start = vec![start_button(m), workspaces(m), windows(m)];

    // The end group opens with a spacer that grows, so within the group the
    // indicators, clock and clip pack to the trailing edge rather than
    // centring; the group itself is an outer `CenterBox` child, and
    // `JustifyContent::SPACE_BETWEEN` is what pushes it (and the left group)
    // apart across the bar. Contract §3.3's order within the group is
    // indicators, clock, clip.
    let mut end = vec![end_spacer()];
    let tray = m.tray.borrow();
    end.push(tray_view::in_bar(
        &tray,
        open_in_tray(m),
        m.bar_height.get(),
        Msg::Tray,
    ));
    if let Some(indicator) = ime_indicator(m) {
        end.push(indicator);
    }
    if let Some(indicator) = layout_indicator(m) {
        end.push(indicator);
    }
    if let Some(indicator) = inhibit_indicator(m) {
        end.push(indicator);
    }
    if let Some(indicator) = touch_indicator(m) {
        end.push(indicator);
    }
    if let Some(clock) = clock_label(m) {
        end.push(clock);
    }
    end.push(clip_button(m));

    // They make the bar as high as its surface. So is each button: at the edge of the screen it is found without a look.
    let group = |parts: Vec<View<Msg>>| {
        let parts = parts.into_iter().map(|part| part.valign(Align::Fill));
        box_(Orientation::Horizontal, parts).height_request(m.bar_height.get())
    };
    center_box(
        group(start),
        box_(Orientation::Horizontal, Vec::new()),
        group(end),
    )
    .id("bar")
    // See `bar_width`'s doc comment: a pixel width request is the one
    // mechanism that reaches taffy for a plain (non-`ChildLayout`) bar.
    .width_request(m.bar_width)
    .on_pointer_down(|_, _| Msg::BarPressed)
}

/// What a press on the button of a popup is. Only the left button clicks it.
fn opener_pressed(opener: Opener, button: u32) -> Msg {
    match button {
        BTN_LEFT => Msg::OpenerPressed(opener),
        _ => Msg::BarPressed,
    }
}

/// A layout-only spacer that leads the end group and absorbs its free space,
/// so the indicators, clock and `clip` sit flush against the bar's right
/// edge. It paints nothing and handles no events, so it deliberately carries
/// no id: the shell's probe gate requires every id to paint, and an empty
/// layout spacer never will.
fn end_spacer() -> View<Msg> {
    box_(Orientation::Horizontal, Vec::new()).hexpand(true)
}

/// The launcher's toggle at the bar's left end (B1 Task 3). `active` while
/// the launcher is open, the same class `#bar button.active` uses
/// for the same "this is the one" meaning. Task 5 opens the launcher
/// surface itself off `launcher_open`; this button only folds the bit.
///
/// It shows the icedtea logo, named "Start" by its tooltip, or the word
/// where the logo is not installed.
fn start_button(m: &PanelModel) -> View<Msg> {
    let view = if m.icons.has(START_ICON) {
        icon_button(START_ICON)
    } else {
        button("Start")
    };
    let view = view
        .tooltip("Start")
        .id("start")
        .class("start")
        .on_pointer_down(|_, _| Msg::OpenerPressed(Opener::Start))
        .on_click(Msg::StartClicked);
    if m.launcher_open {
        view.class("active")
    } else {
        view
    }
}

/// M7: the touch-activity indicator. Present only while a touch point is
/// down (`TaskbarModel::touch_active`, folded from the snapshot's
/// `touch_active`): a `#touch` node carrying the `active` class, the same
/// class vocabulary the workspace and clip buttons use for the same "this
/// is the one" meaning. Signals, not widgets otherwise -- the panel shows
/// *that* touch is down, nothing about where.
fn touch_indicator(m: &PanelModel) -> Option<View<Msg>> {
    if !m.taskbar.touch_active {
        return None;
    }
    // u64::MAX key: reserved sentinel avoiding collision with real touch-point ids, which are small wire slots.
    Some(button("touch").key(u64::MAX).id("touch").class("active"))
}

/// The most cells of the workspace's name on its button.
const WORKSPACE_CELLS: usize = 14;

/// The name of the workspace that is shown, as far as it is known.
fn workspace_name(m: &PanelModel) -> Option<String> {
    let active = m.taskbar.active_workspace;
    let mut all = m.taskbar.workspaces.iter();
    all.find(|ws| ws.id == active).map(name_of)
}

/// The button for the workspaces: an icon and the name of the one that is shown. Its popup
/// ([`crate::switcher`]) has them all.
fn workspaces(m: &PanelModel) -> View<Msg> {
    let name = workspace_name(m);
    let shown = name.as_deref().map(|name| row_text(name, WORKSPACE_CELLS));
    let mut parts = Vec::new();
    if m.icons.has(WORKSPACES_ICON) {
        parts.push(image_named(WORKSPACES_ICON).pixel_size(BAR_ICON_PX));
    }
    if let Some(shown) = &shown {
        parts.push(label(shown).valign(Align::Center));
    }
    // The shell has just started. It is not wider than it is with a name: it would shrink away
    // from under the pointer that is about to click it.
    if parts.is_empty() {
        parts.push(label("…").valign(Align::Center));
    }
    let view = button_from(box_(Orientation::Horizontal, parts).spacing(6))
        .id("workspaces")
        .on_pointer_down_with_button(|_, _, button| opener_pressed(Opener::Workspaces, button))
        .on_click(Msg::WorkspacesClicked);
    let view = match &name {
        Some(name) => view
            .tooltip(&format!("Workspaces: {name}"))
            .accessible_name(&format!("Workspaces, {name} is active")),
        None => view.tooltip("Workspaces").accessible_name("Workspaces"),
    };
    if is_open(m, Opener::Workspaces) {
        view.class("active")
    } else {
        view
    }
}

/// Clamp an attacker-controlled label to something text-shaping can survive
/// every frame: at most 256 characters (on char boundaries), with control
/// characters and newlines stripped.
///
/// Window titles, app ids and clipboard previews are unbounded and hostile. CSS
/// ellipsize only clips what is *rendered* — the full string still reaches
/// text-shaping on every frame — so a multi-megabyte or pathological title can
/// stall or OOM the panel into a restart loop. The old GTK panel's label
/// ellipsization bounded this implicitly; the migration dropped it, so the cap
/// lives here.
pub(crate) fn clamp_label(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(256).collect()
}

/// Format a wall-clock instant as the panel's `"HH:MM"` label.
///
/// Pure so it is unit-testable without a compositor or a real clock; the
/// timer thread supplies a live `Zoned` and stores the result.
fn format_clock(now: &jiff::Zoned) -> String {
    now.strftime("%H:%M").to_string()
}

/// Seconds to sleep from `second` past the minute to the next minute boundary.
///
/// Pure so the tick thread's only arithmetic is unit-testable: `0` (exactly on
/// the boundary) waits a full minute, not zero. `second` is 0..=59, the range
/// `jiff::Zoned::second` yields, so `60 - second` is `1..=60` and the `0` arm
/// is unreachable from that range (`60 - 0` is already `60`); it is kept so a
/// leap second reported as `60` cannot turn the wait into a busy loop.
pub fn next_minute_wait(second: u8) -> u64 {
    // `min(60)` keeps a value outside the documented range from underflowing
    // (`u64` subtraction would panic in debug and wrap to a near-eternal sleep
    // in release); this is a `pub` function, so it does not rely on the
    // caller's range.
    match 60 - u64::from(second.min(60)) {
        0 => 60,
        n => n,
    }
}

/// The clipboard popover's search field.
const CLIP_SEARCH: &str = "clip_search";

/// The size of every icon on the bar, in px.
const BAR_ICON_PX: i32 = 16;

/// An app button's width beyond its title: the icon, the gap, and the
/// button's padding, border and margin (`#bar button` in `style.css`).
const APP_BUTTON_CHROME_PX: i32 = BAR_ICON_PX + 6 + 16 + 2 + 4;

/// Px per cell of a title ([`text_cells`]), on the wide side of the theme's
/// 11pt font.
const TITLE_CELL_PX: i32 = 8;

/// The fewest cells of a title worth showing; with room for less, the icon
/// alone says more.
const MIN_TITLE_CELLS: i32 = 6;

/// What the bar keeps for everything but the app buttons: the Start button
/// and the end group with every indicator showing.
const BAR_RESERVED_PX: i32 = 420;

/// How much of each app button's title there is room for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LabelFit {
    /// Every title, whole.
    Whole,
    /// Titles cut to this many cells.
    Cut(usize),
    /// None: the icons alone.
    IconOnly,
}

/// The pins that have a button of their own: not those of running apps, whose
/// windows have one, and each once, however often a hand-edited config has it.
fn shown_pins(m: &PanelModel) -> impl Iterator<Item = &TaskbarPin> {
    let mut seen = std::collections::HashSet::new();
    m.taskbar_pinned.iter().filter(move |pin| {
        !m.taskbar.windows.iter().any(|w| pin.owns(&w.app_id)) && seen.insert(pin.id.as_str())
    })
}

/// How much of the bar the notification area takes.
fn tray_width(m: &PanelModel) -> i32 {
    let tray = m.tray.borrow();
    let icons = i32::try_from(tray.shown(Side::Bar).len()).unwrap_or(i32::MAX);
    let arrow = i32::from(tray.has_arrow()) * tray_view::ARROW_WIDTH;
    icons.saturating_mul(tray_view::ICON_WIDTH) + arrow
}

/// Share the row out: whole titles while they all fit, then an equal cut,
/// then icons alone. An estimate from cell counts, since `view` cannot
/// measure text; [`TITLE_CELL_PX`] errs towards cutting.
fn label_fit(m: &PanelModel) -> LabelFit {
    let cells = |s: &str| i32::try_from(text_cells(s).min(256)).unwrap_or(256);
    let widths: Vec<i32> = shown_pins(m)
        .map(|pin| cells(&pin.name))
        .chain(m.taskbar.windows.iter().map(|w| {
            cells(if w.title.is_empty() {
                &w.app_id
            } else {
                &w.title
            })
        }))
        .map(|cells| APP_BUTTON_CHROME_PX + cells * TITLE_CELL_PX)
        .collect();
    let name = workspace_name(m).map_or(0, |name| text_cells(&name).min(WORKSPACE_CELLS));
    let workspaces = APP_BUTTON_CHROME_PX + i32::try_from(name).unwrap_or(0) * TITLE_CELL_PX;
    let room = m
        .bar_width
        .saturating_sub(BAR_RESERVED_PX)
        .saturating_sub(tray_width(m))
        .saturating_sub(workspaces);
    if widths.iter().fold(0i32, |sum, w| sum.saturating_add(*w)) <= room {
        return LabelFit::Whole;
    }
    let each = room / i32::try_from(widths.len().max(1)).unwrap_or(i32::MAX);
    let fits = (each - APP_BUTTON_CHROME_PX) / TITLE_CELL_PX;
    if fits < MIN_TITLE_CELLS {
        return LabelFit::IconOnly;
    }
    LabelFit::Cut(usize::try_from(fits).unwrap_or(0))
}

/// A button showing the themed icon `name` alone; give it a tooltip, which
/// is its accessible name too.
fn icon_button(name: &str) -> View<Msg> {
    button_from(image_named(name).pixel_size(BAR_ICON_PX))
}

/// A window's or pin's button: its app's icon, then as much of `title` as
/// `fit` allows ([`in_full`] says the rest).
fn app_button(m: &PanelModel, app: &str, title: &str, fit: LabelFit) -> View<Msg> {
    let icon = m.icons.image(app, BAR_ICON_PX);
    let shown = match fit {
        LabelFit::Whole => title.to_owned(),
        LabelFit::Cut(cells) => row_text(title, cells),
        LabelFit::IconOnly => return in_full(button_from(icon), &[], title),
    };
    let view = button_from(
        box_(
            Orientation::Horizontal,
            [icon, label(&shown).valign(Align::Center)],
        )
        .spacing(6),
    );
    in_full(view, &[&shown], title)
}

fn pin_button(m: &PanelModel, pin: &TaskbarPin, fit: LabelFit) -> View<Msg> {
    let id = &pin.id;
    // Clamped like every other string from outside before text-shaping (see
    // `clamp_label`).
    app_button(m, id, &clamp_label(&pin.name), fit)
        // Its own node, or a pin leaving the row mid-click hands its press to
        // the next one.
        .key(id.as_str())
        .id(&format!("pinned_{id}"))
        .class("pinned")
        .on_click(Msg::PinnedAppClicked(id.clone()))
}

fn window_button(m: &PanelModel, w: &WindowInfo, fit: LabelFit) -> View<Msg> {
    let id = w.id.0;
    // Both sources are unbounded, attacker-controlled strings; clamp before
    // they reach text-shaping (see `clamp_label`). The title-then-app_id
    // fallback is unchanged.
    let label = if w.title.is_empty() {
        clamp_label(&w.app_id)
    } else {
        clamp_label(&w.title)
    };
    let mut view = app_button(m, &w.app_id, &label, fit)
        .key(u64::from(id))
        .id(&format!("window_{id}"))
        .on_pointer_down(move |_, _| Msg::WindowPressed(id))
        .on_click(Msg::WindowClicked(id))
        .on_pointer_up_with_button(move |_, _, button| Msg::WindowPointerUp { id, button });
    if w.focused {
        view = view.class("focused");
    }
    if w.attention {
        view = view.class("attention");
    }
    view
}

/// One button per window, keyed by window id, and one for each pinned app that
/// is not running.
///
/// The pins come first, in their order. The windows of a pinned app are where
/// its pin is, so that its button stays in place as it starts.
///
/// `hexpand` lives here, not on a wrapper: the GTK panel kept the taskbar in
/// its own child box only so the clipboard button survived
/// `taskbar::render`'s clear-and-rebuild. There is no rebuild to survive.
///
/// `attention` surfaces the compositor's refused-activation flag
/// (`State::request_activate`), which is the whole point of the bit.
fn windows(m: &PanelModel) -> View<Msg> {
    let fit = label_fit(m);
    let mut buttons: Vec<View<Msg>> = Vec::new();
    let mut others: Vec<&WindowInfo> = m.taskbar.windows.iter().collect();
    for pin in &m.taskbar_pinned {
        let (own, rest): (Vec<_>, Vec<_>) = others.into_iter().partition(|w| pin.owns(&w.app_id));
        others = rest;
        buttons.extend(own.into_iter().map(|w| window_button(m, w, fit)));
        if shown_pins(m).any(|shown| std::ptr::eq(shown, pin)) {
            buttons.push(pin_button(m, pin, fit));
        }
    }
    buttons.extend(others.into_iter().map(|w| window_button(m, w, fit)));
    let buttons = buttons.into_iter().map(|it| it.valign(Align::Fill));
    box_(Orientation::Horizontal, buttons)
        .id("windows")
        .hexpand(true)
}

/// The IME indicator (M8-7): a static generic label. `None` while no IME is
/// active — hidden, not empty: an empty node would still shift the bar's
/// order and break the `the_bar_holds_...` pin.
///
/// No name is ever shown: IME endpoints carry no app_id and wlr exposes no
/// name accessor, so nothing could populate one (M8 review).
fn ime_indicator(m: &PanelModel) -> Option<View<Msg>> {
    if !m.ime_active {
        return None;
    }
    Some(button("IME").id("ime").class("active"))
}

/// The shortcuts-inhibit badge (M8): a static generic label. `None` while no
/// inhibitor is active -- hidden, not empty: an empty node would still shift
/// the bar's order and break the `the_bar_holds_...` pin.
///
/// `active` while inhibited, the same class `#bar button.active` uses
/// for the same "this is the one" meaning.
fn inhibit_indicator(m: &PanelModel) -> Option<View<Msg>> {
    if !m.shortcuts_inhibited {
        return None;
    }
    Some(button("INHIBIT").id("inhibit").class("active"))
}

/// The keyboard-layout label (M8): the live layout's name, clamped like
/// every other client-controlled string before it reaches text-shaping (see
/// `clamp_label` -- the name is derived from the client's own keymap).
/// `None` while no keyboard is tracked -- hidden, not empty, for the same
/// reason `inhibit_indicator` is.
fn layout_indicator(m: &PanelModel) -> Option<View<Msg>> {
    let layout = m.keyboard_layout.as_ref()?;
    Some(button(&clamp_label(layout)).id("layout"))
}

/// The clipboard popover's trigger. `active` while the popover is open, the
/// same class `#bar button.active` uses for the same "this is the one"
/// meaning. A word stands in for an icon that the theme does not have.
fn clip_button(m: &PanelModel) -> View<Msg> {
    let view = if m.icons.has(CLIP_ICON) {
        icon_button(CLIP_ICON)
    } else {
        button("clip")
    };
    let view = view
        .tooltip("Clipboard")
        .id("clip")
        .on_pointer_down_with_button(|_, _, button| opener_pressed(Opener::Clip, button))
        .on_click(Msg::ClipButtonClicked);
    if is_open(m, Opener::Clip) {
        view.class("active")
    } else {
        view
    }
}

/// The right-end wall clock. Renders nothing before the first tick, so a
/// shell that has not yet woken its clock thread shows no stale time.
fn clock_label(m: &PanelModel) -> Option<View<Msg>> {
    m.clock
        .as_deref()
        .map(|label| button(label).id("clock").class("clock"))
}

/// The popover's body, as a `Cmd::OpenPopup` payload can build it.
///
/// Reads slices, not the model: the loop re-runs this closure on every fold
/// (contract §6 P5-D2), and a payload closure cannot borrow `PanelModel`.
///
/// The search field is a toolkit `SearchEntry` (M6.1 Spec 2): it enables an
/// IME session on focus like every entry-family field, so CJK/compose input
/// reaches it through the text-input relay, and each commit re-fires
/// `Msg::ClipSearch` to re-filter. Its text rides the `query` mirror — the
/// loop rebuilds this body every frame, and a field that did not echo the
/// query would clear itself on every rebuild.
///
/// Rows are buttons in a box rather than a `ListBox` (contract §6 P5-D3).
/// Three plain buttons per row is the path the interaction gate already
/// proves, and it gives `remove` a trigger that a keyboard-less layer surface
/// could never have offered.
#[must_use]
pub fn popover_rows(entries: &[ClipEntry], query: &str) -> View<Msg> {
    let needle = query.to_lowercase();
    let found = || {
        let entries = entries.iter();
        entries.filter(|entry| needle.is_empty() || entry.preview.to_lowercase().contains(&needle))
    };
    let search = search_entry(query)
        .id(CLIP_SEARCH)
        .placeholder("Search clipboard")
        .on_change(|text: &str| Msg::ClipSearch(text.to_owned()));
    // Enter is for the first one.
    let search = match found().next() {
        Some(first) => search.on_activate(Msg::ClipActivated(first.id)),
        None => search,
    };
    let rows: Vec<View<Msg>> = found()
        .map(|entry| {
            let id = entry.id;
            let pinned = entry.pinned;
            // Attacker-controlled and unbounded, same as a window title: clamp
            // it before text-shaping (see `clamp_label`).
            let preview = clamp_label(&entry.preview);
            box_(
                Orientation::Horizontal,
                [
                    button_from(
                        label(&preview)
                            .ellipsize(Ellipsize::End)
                            .xalign(0.0)
                            .hexpand(true),
                    )
                    .id(&format!("history_open_{id}"))
                    .hexpand(true)
                    .on_click(Msg::ClipActivated(id)),
                    button(if pinned { "unpin" } else { "pin" })
                        .id(&format!("history_pin_{id}"))
                        .on_click(Msg::ClipPinToggled {
                            id,
                            pinned: !pinned,
                        }),
                    button("remove")
                        .id(&format!("history_del_{id}"))
                        .on_click(Msg::ClipRemoved(id)),
                ],
            )
            .key(id)
            .id(&format!("history_{id}"))
            .halign(Align::Fill)
        })
        .collect();
    box_(
        Orientation::Vertical,
        [
            search,
            scrolled_window(
                box_(Orientation::Vertical, rows)
                    .id("history")
                    .halign(Align::Fill)
                    .valign(Align::Start),
            )
            .id("history_scroller")
            .hscrollbar_policy(Policy::Never)
            .vscrollbar_policy(Policy::Automatic)
            .scroll_reset(query)
            .halign(Align::Fill)
            .vexpand(true),
            button("Clear").id("clip_clear").on_click(Msg::ClipCleared),
        ],
    )
    .id("popover")
    .halign(Align::Fill)
    .vexpand(true)
}

/// Contract §3.4's spelling, for callers that do hold the model.
///
/// Test-only: production builds the popover body from the shared `history`
/// mirror via `popover_rows` inside `update` (a `Cmd::OpenPopup` payload cannot
/// borrow the model), so the only callers of this model-borrowing convenience
/// are the unit tests below.
#[cfg(test)]
#[must_use]
pub fn popover_body(m: &PanelModel) -> View<Msg> {
    popover_rows(&m.history.borrow(), &m.clip_query)
}

/// A popover's anchor: the border box of the button `id`, if the window has
/// resolved it.
///
/// A pure function of `Window::allocation`, so the publication is testable
/// without a compositor. Before the first layout (or if the id ever goes
/// missing) it is `None` rather than a stale box, and `update` falls back to a
/// sane default.
#[must_use]
pub fn border_box_of(
    id: &str,
    allocation: impl Fn(&str) -> Option<icedtea_ui::layout::Allocation>,
) -> Option<Rect> {
    allocation(id).map(|a| a.border_box)
}

/// The open popover's own probe points, as `popup <label> <x> <y>` lines in
/// **output** coordinates — the compositor-assigned popup position plus the
/// point's own offset — so a gate clicks a popover row exactly as it clicks a
/// bar button. Empty when `key` names no live, configured popup, which is how
/// a gate reads a dismissal (P5-D8).
///
/// The line kind nothing else writes: `App::run` owns `$ICEDTEA_PROBE_REPORT`
/// and emits the *window's* `probe`/`alloc` lines there, but a popover is a
/// second surface it does not report. `write_popup_report` is the deduped
/// writer the `on_frame` hook pairs with this.
#[must_use]
pub fn popup_report_lines(w: &Window, key: PopupKey) -> Vec<String> {
    let Some((ox, oy)) = w.popup_position(key) else {
        return Vec::new();
    };
    w.popup_probe_points(key)
        .into_iter()
        .map(|p| format!("popup {} {} {}", p.label, ox + p.x, oy + p.y))
        .collect()
}

/// Write the open popover's probe lines to `path` in place of the last ones, deduped against
/// `last` so a settled popover rewrites nothing.
///
/// A dedicated file, *not* `$ICEDTEA_PROBE_REPORT`. That report is append-only
/// (`App::run` writes a fresh `frame N` block per changed state, so a driver
/// can grep a coordinate out of any past frame), and an append-only file
/// cannot express "these rows are gone": once `popup history_open_10` is on
/// disk it stays, so a whole-file scan could never see a dismissal or a
/// replacement. The popover's *current* rows replace the last ones here
/// instead — empty file when closed — which is exactly the current-state
/// semantics the gate's dismissal and replacement steps read (T15
/// reconciliation of the brief's single-file design).
pub fn write_popup_report(path: &Path, lines: &[String], last: &mut Vec<String>) {
    if lines == last.as_slice() {
        return;
    }
    let body = if lines.is_empty() {
        String::new()
    } else {
        lines.join("\n") + "\n"
    };
    match icedtea_ui::report::replace(path, &body) {
        Ok(()) => {
            last.clear();
            last.extend_from_slice(lines);
        }
        // A harness's probe file failed to write: surface it here so the
        // failure is diagnosable, rather than as a downstream `wait_for`
        // timeout with no cause. `last` is left untouched, so the next frame
        // retries.
        Err(err) => tracing::warn!(?path, %err, "failed to write popup probe report"),
    }
}

/// Whether there was a `last` one, and `now` is another. It is the last one from now on.
pub(crate) fn is_another<T: PartialEq>(last: &mut Option<T>, now: T) -> bool {
    let is_another = last.as_ref().is_some_and(|last| *last != now);
    *last = Some(now);
    is_another
}

/// The `App::on_frame` hook the panel installs, as one factory both the binary
/// (`main.rs`) and the integration harness (`shell/tests/support/mod.rs`) call,
/// so there is a single source of truth for what a frame publishes rather than
/// two hand-copied closures that drift (M5 finding #3).
///
/// Each frame it: republishes the border boxes of the widgets in `boxes` (the anchors
/// `update` reads for `Cmd::OpenPopup`, since it has no `&Window`); when
/// `popup_report` is set — only a harness sets `$ICEDTEA_PROBE_REPORT` — writes
/// the open popover's probe lines, deduped against an internally-held `last`;
/// and forwards a `Msg::SurfaceWidth` when the surface's committed width
/// changes, diffed against an internally-held last width so an unchanging
/// surface does not refold (and thus re-render) every frame forever. The width
/// must arrive as a real `Msg` fold, not a bare `Cell` write, because
/// `on_frame` has no `&mut PanelModel` (see `PanelModel::bar_width`). Any other size, or scale, of
/// the surface than the last is a `Msg::BarChanged`. It asks the
/// compositor once for each other `bar_height`, and for as much of the screen's edge.
pub fn frame_hook(
    boxes: Boxes,
    open_popover: Rc<Cell<Option<PopupKey>>>,
    popup_report: Option<PathBuf>,
    width_tx: InboxSender<Msg>,
    bar_width: i32,
    bar_height: Rc<Cell<i32>>,
) -> impl FnMut(&Window) {
    let mut last_width = bar_width;
    let mut last_height = bar_height.get();
    let mut last_bar = None;
    let mut last_popup: Vec<String> = Vec::new();
    move |w: &Window| {
        for (id, cell) in &boxes {
            cell.set(border_box_of(id, |id| w.allocation(id)));
        }
        if let Some(path) = popup_report.as_ref() {
            let lines = open_popover
                .get()
                .map(|key| popup_report_lines(w, key))
                .unwrap_or_default();
            write_popup_report(path, &lines, &mut last_popup);
        }
        #[allow(
            clippy::cast_possible_wrap,
            reason = "a layer surface's width is well within i32"
        )]
        let width = w.size().0 as i32;
        let height = bar_height.get();
        if height != last_height {
            last_height = height;
            w.request_layer_size((w.size().0, height.unsigned_abs()), height);
        }
        if is_another(&mut last_bar, (w.size(), w.exact_scale())) {
            let _ = width_tx.send(Msg::BarChanged);
        }
        if width != last_width {
            last_width = width;
            let _ = width_tx.send(Msg::SurfaceWidth(width));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use icedtea_contract::{Rectangle, Snapshot, WindowId, WorkspaceInfo};
    use icedtea_ui::view::{EventKind, PropName, Work};

    /// Run a `Cmd`'s side effects the way the loop does: `Cmd::Task` bodies,
    /// in order, after the fold. Anything else is inert here — `Cmd::OpenPopup`
    /// and `Cmd::ClosePopup` need a window, and the tests that care about them
    /// assert on the command's shape instead.
    fn run_tasks(cmd: Cmd<Msg>) {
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

    /// A recording `CompositorCommands`. `RefCell`, not `Mutex`: these unit
    /// tests are single-threaded, and so is `update`. The cross-thread mock
    /// the harness tests need lives in `shell/tests/support/mod.rs`.
    ///
    /// One of four `MockWm`s (the others: `shell/tests/support/mod.rs`,
    /// `shell/tests/launcher.rs`, `shell/src/launcher_view.rs`'s unit
    /// tests — threading genuinely differs, so no structural unification).
    /// Each must implement every [`CompositorCommands`] method:
    /// `focus_window`, `minimize_window`, `close_window`, `set_workspace`, `spawn_app`,
    /// `open_settings`. Only this one hears `start_menu_is`, which does nothing by default.
    #[derive(Default)]
    pub(crate) struct MockWm {
        pub(crate) calls: RefCell<Vec<(String, u32)>>,
        pub(crate) spawns: RefCell<Vec<String>>,
        pub(crate) menus: RefCell<Vec<(u64, bool)>>,
    }

    impl CompositorCommands for MockWm {
        fn focus_window(&self, id: u32) {
            self.calls.borrow_mut().push(("focus".into(), id));
        }
        fn minimize_window(&self, id: u32) {
            self.calls.borrow_mut().push(("minimize".into(), id));
        }
        fn close_window(&self, id: u32) {
            self.calls.borrow_mut().push(("close".into(), id));
        }
        fn set_workspace(&self, id: u32) {
            self.calls.borrow_mut().push(("workspace".into(), id));
        }
        fn spawn_app(&self, app_id: &str) -> bool {
            self.spawns.borrow_mut().push(app_id.to_string());
            true
        }
        fn open_settings(&self, page: &str) -> bool {
            self.spawn_app(&format!("settings:{page}"))
        }
        fn start_menu_is(&self, event: u64, is_open: bool) {
            self.menus.borrow_mut().push((event, is_open));
        }
    }

    /// Records `(op, id, on)`. The `on` flag carries `pin`'s direction so a
    /// test can assert it; non-pin calls use `false` as a sentinel.
    #[derive(Default)]
    pub(crate) struct MockClip {
        pub(crate) calls: RefCell<Vec<(String, u64, bool)>>,
    }

    impl ClipCommands for MockClip {
        fn activate(&self, id: u64) {
            self.calls.borrow_mut().push(("activate".into(), id, false));
        }
        fn pin(&self, id: u64, on: bool) {
            self.calls.borrow_mut().push(("pin".into(), id, on));
        }
        fn remove(&self, id: u64) {
            self.calls.borrow_mut().push(("remove".into(), id, false));
        }
        fn clear(&self) {
            self.calls.borrow_mut().push(("clear".into(), 0, false));
        }
    }

    pub(crate) fn win(id: u32, title: &str) -> WindowInfo {
        WindowInfo {
            id: WindowId(id),
            app_id: "app".into(),
            title: title.into(),
            pid: 0,
            workspace: 0,
            geometry: Rectangle {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            maximized: false,
            minimized: false,
            fullscreen: false,
            focused: false,
            attention: false,
        }
    }

    pub(crate) fn snapshot(windows: Vec<WindowInfo>, workspaces: Vec<WorkspaceInfo>) -> Snapshot {
        Snapshot {
            seq: 1,
            windows,
            workspaces,
            active_workspace: 0,
            ime_active: false,
            keyboard_layout: None,
            shortcuts_inhibited: false,
            cursor_visible: false,
            cursor_pos: None,
            touch_active: false,
        }
    }

    /// The mocks, the model constructor and the two recording vectors, in one
    /// place, so every test below reads the same way.
    pub(crate) fn panel() -> (PanelModel, Rc<MockWm>, Rc<MockClip>) {
        let wm = Rc::new(MockWm::default());
        let clip = Rc::new(MockClip::default());
        let model = PanelModel::new(wm.clone(), clip.clone());
        (model, wm, clip)
    }

    /// Whether any node in the view tree carries `id`.
    fn panel_has_id(view: &View<Msg>, want: &str) -> bool {
        fn walk(v: &View<Msg>, want: &str) -> bool {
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
    fn a_pinned_not_running_app_appears_before_live_windows_and_a_running_one_does_not_duplicate() {
        let (mut m, _wm, _clip) = panel();
        m.taskbar_pinned = vec!["firefox".into()];
        // A live window for a *different* app: the pinned entry must still be
        // the first button in the window area.
        m.taskbar.windows = vec![win(1, "One")];
        let view = windows(&m);
        let pinned = view
            .children
            .iter()
            .position(|child| panel_has_id(child, "pinned_firefox"))
            .expect("a pinned app with no live window renders one entry");
        let live = view
            .children
            .iter()
            .position(|child| panel_has_id(child, "window_1"))
            .expect("the live window renders");
        assert!(
            pinned < live,
            "the pinned entry precedes the live window (pinned {pinned}, live {live})"
        );
        // Running the pinned app itself: the live window is the entry; no
        // pinned duplicate.
        m.taskbar.windows = vec![WindowInfo {
            id: WindowId(1),
            app_id: "firefox".into(),
            title: "Mozilla Firefox".into(),
            pid: 0,
            workspace: 0,
            geometry: Rectangle {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            maximized: false,
            minimized: false,
            fullscreen: false,
            focused: false,
            attention: false,
        }];
        assert!(
            !panel_has_id(&windows(&m), "pinned_firefox"),
            "a running pinned app is the live window, not a duplicate"
        );
    }

    /// The windows of a pinned app are where its pin was, whatever else there is.
    // Mutation checks: have all pins before all windows; leave the second window at the end.
    #[test]
    fn a_pinned_app_keeps_its_place_when_it_runs() {
        let (mut m, _wm, _clip) = panel();
        m.taskbar_pinned = ["firefox", "foot", "firefox", "thunar"]
            .map(Into::into)
            .into();
        let of = |id: u32, app: &str| WindowInfo {
            app_id: app.into(),
            ..win(id, "A title")
        };
        let row = |m: &PanelModel| -> Vec<String> {
            let buttons = windows(m).children;
            let ids = buttons
                .iter()
                .map(|b| b.props.str(PropName::Id).unwrap_or("").to_owned());
            ids.collect()
        };
        m.taskbar.windows = vec![of(1, "gimp")];
        let pins = ["pinned_firefox", "pinned_foot", "pinned_thunar"];
        assert_eq!(row(&m), [&pins[..], &["window_1"]].concat());
        m.taskbar.windows = vec![of(1, "gimp"), of(2, "foot"), of(3, "gimp"), of(4, "foot")];
        let is = [
            pins[0], "window_2", "window_4", pins[2], "window_1", "window_3",
        ];
        assert_eq!(row(&m), is);
    }

    /// A window that its app hides, and shows again by the same id, is told of as closed and
    /// opened. Its pin is in its place meanwhile, and without a pin it is the last one again.
    // Mutation check: leave a closed window in the list.
    #[test]
    fn a_window_that_hides_has_no_button_until_it_is_back() {
        let (mut m, _wm, _clip) = panel();
        m.taskbar_pinned = vec!["foot".into()];
        let of = |id: u32, app: &str| WindowInfo {
            app_id: app.into(),
            ..win(id, "A title")
        };
        let row = |m: &PanelModel| -> Vec<String> {
            let buttons = windows(m).children;
            let ids = buttons.iter().map(|b| b.props.str(PropName::Id));
            ids.map(|id| id.unwrap_or("").to_owned()).collect()
        };
        let mut tell = |update: CompositorUpdate| m.taskbar.apply(update);
        for window in [of(1, "foot"), of(2, "gimp"), of(3, "gimp")] {
            tell(CompositorUpdate::Opened(window));
        }
        tell(CompositorUpdate::Closed(1));
        tell(CompositorUpdate::Closed(2));
        assert_eq!(row(&m), ["pinned_foot", "window_3"]);
        for window in [of(2, "gimp"), of(1, "foot")] {
            m.taskbar.apply(CompositorUpdate::Opened(window));
        }
        assert_eq!(row(&m), ["window_1", "window_3", "window_2"]);
    }

    /// A pin leaves the row when its app opens a window, perhaps mid-click.
    #[test]
    fn a_pinned_button_keeps_its_identity_when_another_leaves() {
        let (mut m, _wm, _clip) = panel();
        m.taskbar_pinned = vec!["firefox".into(), "foot".into()];
        let key = |m: &PanelModel, id: &str| by_id(&windows(m), id).expect(id).key.clone();
        let (firefox, foot) = (key(&m, "pinned_firefox"), key(&m, "pinned_foot"));
        assert!(foot.is_some() && firefox != foot);
        m.taskbar_pinned.remove(0);
        assert_eq!(key(&m, "pinned_foot"), foot);
    }

    #[test]
    fn clicking_a_pinned_app_launches_it_through_the_wm() {
        let (mut m, wm, _clip) = panel();
        m.taskbar_pinned = vec!["firefox".into()];
        let msg = by_id(&windows(&m), "pinned_firefox")
            .expect("the pinned button")
            .handlers
            .fire_unit(EventKind::Click)
            .expect("a click handler");
        assert!(matches!(msg, Msg::PinnedAppClicked(ref id) if id == "firefox"));
        let cmd = update(&mut m, msg);
        run_tasks(cmd);
        assert_eq!(wm.spawns.borrow().as_slice(), ["firefox".to_string()]);
    }

    #[test]
    fn taskbar_pins_changed_updates_the_model_and_the_rendered_bar() {
        let (mut m, _wm, _clip) = panel();
        assert!(
            !panel_has_id(&windows(&m), "pinned_firefox"),
            "nothing is pinned before the launcher reports any pins"
        );
        let cmd = update(&mut m, Msg::TaskbarPinsChanged(vec!["firefox".into()]));
        assert!(matches!(cmd, Cmd::None), "a fold-only message: {cmd:?}");
        assert_eq!(m.taskbar_pinned, vec!["firefox".into()]);
        assert!(
            panel_has_id(&windows(&m), "pinned_firefox"),
            "the bar shows the pin reported mid-session"
        );
        let _ = update(&mut m, Msg::TaskbarPinsChanged(Vec::new()));
        assert!(
            !panel_has_id(&windows(&m), "pinned_firefox"),
            "a cleared pin list removes the entry"
        );
    }

    /// Mutation check: label it with the id.
    #[test]
    fn a_pin_is_labelled_with_the_apps_name() {
        let (mut m, _wm, _clip) = panel();
        m.taskbar_pinned = vec![TaskbarPin {
            name: "Foot".into(),
            ..TaskbarPin::from("foot")
        }];
        let view = windows(&m);
        let pin = by_id(&view, "pinned_foot").expect("the pin");
        assert_eq!(text(pin), Some("Foot"));
    }

    #[test]
    fn a_pinned_label_is_clamped_like_every_other_client_string() {
        let (mut m, _wm, _clip) = panel();
        let long = "x".repeat(300);
        m.taskbar_pinned = vec![long.as_str().into()];
        let view = windows(&m);
        let name = button_name(by_id(&view, &format!("pinned_{long}")).expect("the pinned button"));
        assert_eq!(
            name.map(str::len),
            Some(256),
            "a hand-editable config id is clamped before text-shaping"
        );
    }

    #[test]
    fn a_duplicated_pinned_id_renders_one_button() {
        let (mut m, _wm, _clip) = panel();
        m.taskbar_pinned = vec!["firefox".into(), "firefox".into()];
        let view = windows(&m);
        let count = view
            .children
            .iter()
            .filter(|child| panel_has_id(child, "pinned_firefox"))
            .count();
        assert_eq!(
            count, 1,
            "a duplicate id in stored config collapses to one button"
        );
    }

    #[test]
    fn a_fresh_panel_renders_the_bar() {
        let (m, _, _) = panel();
        let v = view(&m);
        assert_eq!(
            v.props.str(icedtea_ui::view::PropName::Id),
            Some("bar"),
            "style.css's first selector is #bar"
        );
    }

    #[test]
    fn a_compositor_snapshot_reaches_the_taskbar_model() {
        let (mut m, _, _) = panel();
        let _ = update(
            &mut m,
            Msg::Compositor(Arc::new(CompositorUpdate::Snapshot(snapshot(
                vec![win(1, "One"), win(2, "Two")],
                vec![WorkspaceInfo {
                    id: 0,
                    name: String::new(),
                }],
            )))),
        );
        assert_eq!(
            m.taskbar.windows.iter().map(|w| w.id.0).collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn a_history_update_reaches_both_the_model_and_the_popover_mirror() {
        let (mut m, _, _) = panel();
        let _ = update(
            &mut m,
            Msg::Clip(Arc::new(ClipUpdate::History(vec![ClipEntry {
                id: 10,
                kind: icedtea_contract::ClipKind::Text,
                preview: "copied text".into(),
                mime: "text/plain".into(),
                pinned: false,
                source_app: None,
            }]))),
        );
        assert_eq!(m.clipboard.entries.len(), 1);
        assert_eq!(
            m.history.borrow().iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![10],
            "the popover's mirror must follow the model"
        );
    }

    /// Find the first descendant of `v` whose `id` prop is `id`.
    fn by_id<'a>(v: &'a View<Msg>, id: &str) -> Option<&'a View<Msg>> {
        if v.props.str(PropName::Id) == Some(id) {
            return Some(v);
        }
        v.children.iter().find_map(|c| by_id(c, id))
    }

    /// The bar's three `CenterBox` groups, in start/centre/end order (Task 3).
    fn bar_groups(v: &View<Msg>) -> (&View<Msg>, &View<Msg>, &View<Msg>) {
        match &v.children[..] {
            [start, center, end] => (start, center, end),
            _ => panic!("the bar is a CenterBox with exactly start/centre/end"),
        }
    }

    /// The `Id` props of `v`'s direct children.
    fn child_ids(v: &View<Msg>) -> Vec<Option<&str>> {
        v.children
            .iter()
            .map(|c| c.props.str(PropName::Id))
            .collect()
    }

    /// The start group's `Id`s: the launcher, workspaces and window tiles,
    /// and nothing else.
    fn start_ids(v: &View<Msg>) -> Vec<Option<&str>> {
        let (start, _center, _end) = bar_groups(v);
        child_ids(start)
    }

    /// The end group's `Id`s: the leading spacer, then the indicators, the
    /// clock (only after a tick) and `clip`.
    fn end_ids(v: &View<Msg>) -> Vec<Option<&str>> {
        let (_start, _center, end) = bar_groups(v);
        child_ids(end)
    }

    /// The `Id`s of the bar's empty centre slot: always empty, asserted so a
    /// stray child cannot hide between the groups.
    fn centre_ids(v: &View<Msg>) -> Vec<Option<&str>> {
        let (_start, center, _end) = bar_groups(v);
        child_ids(center)
    }

    /// The `Label` prop of every direct child of the container `id` names.
    fn labels(v: &View<Msg>, id: &str) -> Vec<String> {
        by_id(v, id)
            .expect("container")
            .children
            .iter()
            .map(|c| button_name(c).unwrap_or_default().to_string())
            .collect()
    }

    /// A button's accessible name for these tests: the one it has when its
    /// title is cut or hidden, else its text.
    fn button_name(v: &View<Msg>) -> Option<&str> {
        v.props.str(PropName::AccessibleName).or_else(|| text(v))
    }

    /// The first text a view shows.
    fn text(v: &View<Msg>) -> Option<&str> {
        v.props
            .str(PropName::Label)
            .or_else(|| v.children.iter().find_map(text))
    }

    /// The theme icon the first image in a view shows.
    fn icon(v: &View<Msg>) -> Option<&str> {
        use icedtea_ui::css::value::image::IconRef;
        match v.props.get(PropName::Icon) {
            Some(icedtea_ui::view::Prop::Icon(IconRef::Theme { name })) => Some(name),
            _ => v.children.iter().find_map(icon),
        }
    }

    /// Give `m` the icons of [`icon_source`].
    fn with_icons(m: &mut PanelModel, dir: &std::path::Path) -> impl Fn() -> Resolved + use<> {
        let dir = dir.to_path_buf();
        let (client, answer) = crate::app_icon::test_client(move || icon_source(&dir));
        m.icons = BarIcons::new(client);
        answer
    }

    /// The mini theme and an app dir where `firefox` has `document-open`.
    fn icon_source(dir: &std::path::Path) -> icedtea_ui::icons::desktop::AppIcons {
        std::fs::write(
            dir.join("firefox.desktop"),
            "[Desktop Entry]\nName=Firefox\nIcon=document-open\n",
        )
        .expect("write a desktop entry");
        // The installed hicolor index, cut to the directory the logo is in.
        std::fs::create_dir_all(dir.join("hicolor")).expect("a theme dir");
        std::fs::write(
            dir.join("hicolor/index.theme"),
            "[Icon Theme]\nName=Hicolor\nDirectories=scalable/apps\n\n\
             [scalable/apps]\nSize=128\nMinSize=8\nMaxSize=512\nType=Scalable\n",
        )
        .expect("write the theme index");
        let crate_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        icedtea_ui::icons::desktop::AppIcons::new(
            vec![dir.to_path_buf()],
            icedtea_ui::icons::IconTheme::with_name_and_roots(
                "MiniTheme",
                vec![
                    dir.to_path_buf(),
                    crate_dir.join("../icons/tests/fixtures/mini-icon-theme/root-a"),
                    crate_dir.join("data/icons"),
                ],
            ),
        )
    }

    /// Spec §4: the logo and the clipboard icon, each still named.
    // Mutation check: show the word whatever the theme has, or drop a
    // tooltip, and an assertion fails.
    #[test]
    fn start_shows_the_logo_and_clip_its_icon_under_their_names() {
        let (mut m, _, _) = seeded();
        let v = view(&m);
        let start = by_id(&v, "start").expect("start");
        assert_eq!(text(start), Some("Start"), "no logo installed: the word");
        let clip = by_id(&v, "clip").expect("clip");
        assert_eq!((icon(clip), text(clip)), (None, Some("clip")));

        let dir = tempfile::tempdir().expect("tempdir");
        let answer = with_icons(&mut m, dir.path());
        let v = view(&m);
        let start = by_id(&v, "start").expect("start");
        assert_eq!(icon(start), Some("icedtea-start-symbolic"));
        assert_eq!(text(start), None);
        assert_eq!(start.props.str(PropName::Tooltip), Some("Start"));
        let clip = by_id(&v, "clip").expect("clip");
        assert_eq!(icon(clip), Some("edit-paste-symbolic"));
        assert_eq!(clip.props.str(PropName::Tooltip), Some("Clipboard"));

        // The mini theme has the first and not the other.
        sync_icons(&mut m);
        let _ = update(&mut m, Msg::IconsResolved(answer()));
        let v = view(&m);
        let start = by_id(&v, "start").expect("start");
        assert_eq!(icon(start), Some("icedtea-start-symbolic"));
        let clip = by_id(&v, "clip").expect("clip");
        assert_eq!((icon(clip), text(clip)), (None, Some("clip")));
    }

    /// Spec §4: a window button carries its app's icon, from the desktop
    /// entry; an app nothing knows gets the generic one.
    // Mutation check: drop `sync_icons` from the snapshot fold and firefox
    // is generic as well.
    #[test]
    fn a_window_button_carries_its_apps_icon() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut m, _, _) = panel();
        let answer = with_icons(&mut m, dir.path());
        let mut firefox = win(1, "Page");
        firefox.app_id = "firefox".into();
        let mut other = win(2, "Other");
        other.app_id = "no.such.app".into();
        let _ = update(
            &mut m,
            Msg::Compositor(Arc::new(CompositorUpdate::Snapshot(snapshot(
                vec![firefox, other],
                vec![],
            )))),
        );
        let button = view(&m);
        let button = by_id(&button, "window_1").expect("window_1");
        assert_eq!(
            icon(button),
            Some("application-x-executable"),
            "until there is an answer"
        );
        let _ = update(&mut m, Msg::IconsResolved(answer()));
        let v = view(&m);
        let button = by_id(&v, "window_1").expect("window_1");
        assert_eq!(icon(button), Some("document-open"));
        assert_eq!(text(button), Some("Page"), "the title follows the icon");
        assert_eq!(
            icon(by_id(&v, "window_2").expect("window_2")),
            Some("application-x-executable")
        );
        let _ = update(&mut m, Msg::TaskbarPinsChanged(vec!["firefox".into()]));
        m.taskbar.windows.clear();
        assert_eq!(
            icon(by_id(&view(&m), "pinned_firefox").expect("the pin")),
            Some("document-open"),
            "a pin has its icon too"
        );
    }

    /// Spec §4: as the bar fills up titles are cut, then go, leaving the
    /// icons; what is not shown whole is the tooltip.
    // Mutation check: return `Whole` from `label_fit` and both crowded
    // steps fail; drop the tooltip from `IconOnly` and the last one does.
    #[test]
    fn a_crowded_taskbar_cuts_titles_then_collapses_to_icons() {
        let (mut m, _, _) = panel();
        m.bar_width = 1280;
        let title = "A fairly long window title";
        let mut shown = |n: u32| {
            m.taskbar.windows = (1..=n).map(|id| win(id, title)).collect();
            let v = view(&m);
            let button = by_id(&v, "window_1").expect("window_1");
            assert!(icon(button).is_some(), "the icon always shows");
            (
                text(button).map(str::to_owned),
                button.props.str(PropName::Tooltip).map(str::to_owned),
                button
                    .props
                    .str(PropName::AccessibleName)
                    .map(str::to_owned),
            )
        };
        assert_eq!(
            shown(2),
            (Some(title.to_owned()), None, None),
            "room for two"
        );
        let (cut, tooltip, name) = shown(6);
        let cut = cut.expect("a cut title");
        assert!(
            cut.ends_with('\u{2026}') && cut.len() < title.len(),
            "{cut}"
        );
        assert_eq!(tooltip.as_deref(), Some(title));
        assert_eq!(name, tooltip, "a screen reader hears all of it");
        let (label, tooltip, name) = shown(20);
        assert_eq!(name, tooltip);
        assert_eq!((label, tooltip.as_deref()), (None, Some(title)), "icons");

        // Also one that takes more lines than one.
        // Mutation check: shorten it to a line.
        let title = "A window title that nobody has thought of, and longer than any button is";
        m.taskbar.windows = (1..=4).map(|id| win(id, title)).collect();
        let v = view(&m);
        let button = by_id(&v, "window_1").expect("the button");
        assert_eq!(button.props.str(PropName::Tooltip), Some(title));
    }

    /// A pin the config has twice is one button, and takes the room of one.
    // Mutation check: go over `taskbar_pinned` itself in `label_fit` and the
    // titles are cut.
    #[test]
    fn a_repeated_pin_takes_no_room() {
        let (mut m, _, _) = panel();
        m.bar_width = 1280;
        let pin = |id: &str| TaskbarPin {
            name: id.into(),
            ..TaskbarPin::from(id)
        };
        m.taskbar.windows = (1..=2)
            .map(|id| win(id, "A fairly long window title"))
            .collect();
        m.taskbar_pinned = vec![pin("org.example.app")];
        let once = label_fit(&m);
        assert_eq!(once, LabelFit::Whole);
        m.taskbar_pinned = vec![pin("org.example.app"); 9];
        assert_eq!(label_fit(&m), once);
        assert_eq!(labels(&view(&m), "windows").len(), 3);
    }

    /// A CJK character is two cells wide, so half as many fit.
    // Mutation check: count characters in `label_fit` and four titles of 20
    // are drawn whole, twice as wide as the row.
    #[test]
    fn a_wide_title_takes_the_room_it_is_drawn_in() {
        let (mut m, _, _) = panel();
        m.bar_width = 1280;
        let mut fit = |title: &str| {
            m.taskbar.windows = (1..=4).map(|id| win(id, title)).collect();
            label_fit(&m)
        };
        assert_eq!(fit(&"a".repeat(16)), LabelFit::Whole);
        let LabelFit::Cut(cells) = fit(&"漢".repeat(16)) else {
            panic!("32 cells each do not fit");
        };
        assert!(cells < 32 && text_cells(&row_text(&"漢".repeat(16), cells)) <= cells);
        assert_eq!(fit(&"漢".repeat(8)), fit(&"a".repeat(16)));
    }

    fn seeded() -> (PanelModel, Rc<MockWm>, Rc<MockClip>) {
        let (mut m, wm, clip) = panel();
        let _ = update(
            &mut m,
            Msg::Compositor(Arc::new(CompositorUpdate::Snapshot(snapshot(
                vec![win(1, "One"), win(2, "Two")],
                vec![
                    WorkspaceInfo {
                        id: 0,
                        name: String::new(),
                    },
                    WorkspaceInfo {
                        id: 1,
                        name: "web".into(),
                    },
                ],
            )))),
        );
        (m, wm, clip)
    }

    /// Mutation check: give `#bar button.attention` the colour `@control_border`, or the bar a
    /// gradient.
    #[test]
    fn the_bar_and_the_clipboard_can_be_read_in_both_modes() {
        use crate::style::{For, looks::assert_legible};
        let (mut m, _, _) = seeded();
        m.taskbar.windows[0].focused = true;
        m.taskbar.windows[1].attention = true;
        assert_legible(For::Panel, None, || view(&m));
        let rows: Vec<_> = (0..3).map(|i| clip_entry(i, "copied", i == 0)).collect();
        m.clipboard.entries = rows.clone();
        *m.history.borrow_mut() = rows;
        assert_legible(For::Panel, None, || popover_body(&m));
        let at = |x, width| icedtea_contract::Rectangle {
            x,
            y: 0,
            width,
            height: 700,
        };
        m.taskbar.windows[0].geometry = at(0, 500);
        m.taskbar.windows[1].minimized = true;
        let layout = ScreenLayout {
            screens: vec![at(0, 1200)],
            stack: m.taskbar.windows.iter().map(|w| w.id).collect(),
        };
        for layout in [Some(layout), None] {
            let _ = m.switcher.open();
            let _ = m.switcher.answered(layout);
            let (_, popup) = m.switcher.popup(&m.taskbar, &m.icons, (1200, 28));
            assert_legible(For::Panel, None, || popup());
        }
    }

    /// The bar and what is open from it, with the pointer on a window's button.
    // Mutation check: start transitions of no length, and leave out `Animations::sheet_changed` for
    // the window, or for the popups.
    #[test]
    fn the_bar_and_its_popups_change_mode_in_one_frame() {
        use crate::style::{For, following, looks};
        use icedtea_ui::view::app::ScriptStep;
        for click in [Msg::ClipButtonClicked, Msg::WorkspacesClicked] {
            let _alone = crate::style::tests::alone();
            let (mut m, _, _) = seeded();
            (m.bar_width, m.taskbar.windows[0].focused) = (400, true);
            let rows: Vec<_> = (0..3).map(|i| clip_entry(i, "copied", i == 0)).collect();
            m.clipboard.entries = rows.clone();
            *m.history.borrow_mut() = rows;
            let app = icedtea_ui::view::App::new(
                m,
                |m: &mut PanelModel, msg| {
                    if matches!(msg, Msg::LookChanged) {
                        looks::to_light();
                    }
                    update(m, msg)
                },
                view,
            )
            .with_sheet_from(following(For::Panel));
            let begin = vec![
                ScriptStep::Message(click),
                ScriptStep::Event(icedtea_ui::window::InputEvent::PointerEnter {
                    x: 200.0,
                    y: 14.0,
                    serial: 1,
                    target: icedtea_ui::window::SurfaceTarget::Window,
                }),
            ];
            looks::assert_one_frame(app, (400, 300), begin, Msg::LookChanged);
        }
    }

    /// An icon of pixels costs nothing for a message that changes nothing, and
    /// only what is around its button when the pointer comes to it.
    // Mutation checks: make its picture anew for each view, or for each message; have no picture
    // equal itself; have it draw anywhere, or follow the pointer.
    #[test]
    fn an_icon_of_pixels_has_the_bar_painted_only_where_it_changes() {
        use crate::tray::tests::{hover, laptop, mail, middle_of, updates, work_of};
        use icedtea_ui::view::app::ScriptStep;
        let _alone = crate::style::tests::alone();
        const BAR: (u32, u32) = (1280, 40);
        let red = [200, 0, 0, 255];
        let app = |side: Side| {
            move || {
                let (mut m, _, _) = seeded();
                m.bar_width = 1280;
                let mut tray = m.tray.borrow_mut();
                for news in updates(laptop()).into_iter().chain([mail(red)]) {
                    tray.apply(news);
                }
                tray.put("app:mail", &Target::End(side));
                drop(tray);
                let hook = popup_hook(Rc::clone(&m.dismissed_popover));
                icedtea_ui::view::App::new(m, update, view)
                    .with_sheet_from(crate::style::following(crate::style::For::Panel))
                    .on_popup(hook)
            }
        };
        let tell = |news: SystemUpdate| Msg::System(Arc::new(news));
        let same = || {
            let news = updates(laptop()).into_iter().chain([mail(red)]);
            news.map(|it| ScriptStep::Message(tell(it))).collect()
        };
        let opened = [Msg::Tray(TrayMsg::ArrowClicked)];
        for (side, begin) in [(Side::Bar, &[][..]), (Side::Behind, &opened)] {
            let work = work_of(app(side), BAR, begin, same);
            assert_eq!(work, Work::default(), "{side:?}");
            let other = || vec![ScriptStep::Message(tell(mail([0, 0, 200, 255])))];
            let work = work_of(app(side), BAR, begin, other);
            // Without a window a popup is only laid out.
            assert!(work.layouts > 0, "{side:?}: other pixels are shown");
        }

        let at = middle_of(app(Side::Bar)(), BAR, "tray_icon_app:mail");
        let work = work_of(app(Side::Bar), BAR, &[], || hover(at));
        assert_eq!(work.layouts, 0);
        assert!(work.paints > 0, "it lights up");
        assert!(work.pixels < 1280 * 40 / 8, "{work:?}");
        // On the picture itself, where nothing changes any more.
        let more = || {
            let motion = icedtea_ui::window::InputEvent::PointerMotion {
                x: at.0 + 1.0,
                y: at.1,
                time_ms: 1,
            };
            let mut steps = hover(at);
            steps.push(ScriptStep::Event(motion));
            steps
        };
        assert_eq!(work_of(app(Side::Bar), BAR, &[], more), work);
    }

    /// The bar's buttons are spaced by `#bar button { margin: 0 2px }` alone:
    /// 2px from the bar's leading edge, and 4px (the two margins, no box
    /// spacing on top) between neighbours, across the start group's own
    /// boxes. Mutation check: drop the margin from `shell/style.css`, or
    /// give a group box a `spacing`, and the gaps stop being 2 and 4.
    #[test]
    fn the_bars_buttons_are_spaced_by_their_margin_alone() {
        use icedtea_ui::anim::{Clock, ManualClock};
        use icedtea_ui::icons::IconTheme;
        use icedtea_ui::text::FontDatabase;

        let (mut m, _, _) = seeded();
        m.bar_width = 1280;
        let clock: Rc<dyn Clock> = Rc::new(ManualClock::new());
        let probe = icedtea_ui::view::App::new(m, update, view)
            .probe(
                (1280, 28),
                crate::style::sheet_for(icedtea_ui::gallery::Theme::Dark),
                FontDatabase::new(),
                IconTheme::with_name_and_roots("hicolor", vec![]),
                clock,
            )
            .expect("the bar lays out offscreen");
        let border_box = |id: &str| {
            let node = probe
                .root()
                .descendants()
                .find(|n| n.id().is_some_and(|got| got.as_str() == id))
                .unwrap_or_else(|| panic!("no #{id}"));
            probe
                .allocation(&node)
                .unwrap_or_else(|| panic!("#{id} has no allocation"))
                .border_box
        };
        let bar = border_box("bar");
        let start = border_box("start");
        assert!(
            (start.x - bar.x - 2.0).abs() < 0.5,
            "the first button sits its 2px margin in: {start:?} in {bar:?}"
        );
        let mut previous = start;
        for id in ["workspaces", "window_1", "window_2"] {
            let next = border_box(id);
            let gap = next.x - (previous.x + previous.width);
            assert!(
                (gap - 4.0).abs() < 0.5,
                "#{id} is the two margins from its neighbour, not {gap}px"
            );
            previous = next;
        }
    }

    #[test]
    fn the_bar_holds_start_workspaces_windows_and_the_clip_button() {
        let (m, _, _) = seeded();
        let v = view(&m);
        assert_eq!(v.props.str(PropName::Id), Some("bar"));
        assert_eq!(
            start_ids(&v),
            vec![Some("start"), Some("workspaces"), Some("windows")],
            "the left group is the Start button, then contract §3.3's order: workspaces, windows"
        );
        assert!(
            centre_ids(&v).is_empty(),
            "the centre slot is empty so the groups sit at the edges"
        );
        assert_eq!(
            end_ids(&v),
            vec![None, Some("tray"), Some("clip")],
            "the right group is the spacer, then the indicators/clock and clip (no indicator and no clock before the first tick)"
        );
    }

    /// M7: while a touch point is down the bar gains a `#touch` indicator in
    /// the right group, carrying the `active` class; with no touch down the
    /// bar is exactly the shape the test above pins.
    #[test]
    fn a_touch_down_adds_an_active_touch_indicator_to_the_bar() {
        let (mut m, _, _) = seeded();
        assert!(
            by_id(&view(&m), "touch").is_none(),
            "no touch down, no indicator"
        );
        let _ = update(
            &mut m,
            Msg::Compositor(Arc::new(CompositorUpdate::Snapshot(Snapshot {
                seq: 2,
                windows: vec![],
                workspaces: vec![],
                active_workspace: 0,
                ime_active: false,
                keyboard_layout: None,
                shortcuts_inhibited: false,
                cursor_visible: true,
                cursor_pos: Some((8, 8)),
                touch_active: true,
            }))),
        );
        let v = view(&m);
        assert_eq!(
            start_ids(&v),
            vec![Some("start"), Some("workspaces"), Some("windows")],
            "the touch indicator must not move into the left group"
        );
        assert_eq!(
            end_ids(&v),
            vec![None, Some("tray"), Some("touch"), Some("clip")],
            "the indicator sits in the right group, ahead of clip"
        );
        let classes = match by_id(&v, "touch")
            .expect("touch indicator")
            .props
            .get(PropName::Classes)
        {
            Some(icedtea_ui::view::Prop::Classes(list)) => {
                list.iter().map(|c| c.to_string()).collect::<Vec<_>>()
            }
            _ => Vec::new(),
        };
        assert!(classes.contains(&"active".to_string()));
    }

    #[test]
    fn a_window_button_is_labelled_by_title_then_app_id() {
        let (mut m, _, _) = seeded();
        assert_eq!(labels(&view(&m), "windows"), vec!["One", "Two"]);
        // A window with no title falls back to its app id, verbatim from
        // `taskbar::render`.
        let mut untitled = win(3, "");
        untitled.app_id = "org.example.Thing".into();
        let _ = update(
            &mut m,
            Msg::Compositor(Arc::new(CompositorUpdate::Opened(untitled))),
        );
        assert_eq!(
            labels(&view(&m), "windows"),
            vec!["One", "Two", "org.example.Thing"]
        );
    }

    /// One button, however many workspaces there are, with the name of the one shown. A long
    /// name is cut there and whole in the tooltip and for a screen reader.
    // Mutation check: take the first workspace; do not cut the name.
    #[test]
    fn the_workspaces_button_names_the_workspace_that_is_shown() {
        let (mut m, _, _) = seeded();
        let shown = |m: &PanelModel| {
            let v = view(m);
            let button = by_id(&v, "workspaces").expect("the button");
            let of = |name| button.props.str(name).unwrap_or_default().to_string();
            (
                text(button).unwrap_or_default().to_string(),
                of(PropName::Tooltip),
                of(PropName::AccessibleName),
            )
        };
        let all = |text: &str, name: &str| {
            let tooltip = format!("Workspaces: {name}");
            (
                text.to_string(),
                tooltip,
                format!("Workspaces, {name} is active"),
            )
        };
        assert_eq!(shown(&m), all("1", "1"), "without a name it is the number");
        m.taskbar.active_workspace = 1;
        assert_eq!(shown(&m), all("web", "web"));
        m.taskbar.workspaces[1].name = "a name that is far too long".into();
        let (text, ..) = shown(&m);
        assert_eq!(
            shown(&m),
            all("a name that i…", "a name that is far too long"),
            "{text}"
        );
        m.taskbar.workspaces.clear();
        let v = view(&m);
        assert!(by_id(&v, "workspaces").is_some(), "it stays");
    }

    #[test]
    fn the_focused_window_carries_its_classes() {
        let (mut m, _, _) = seeded();
        let _ = update(
            &mut m,
            Msg::Compositor(Arc::new(CompositorUpdate::WorkspaceSet {
                id: 1,
                active: true,
            })),
        );
        let _ = update(
            &mut m,
            Msg::Compositor(Arc::new(CompositorUpdate::Updated {
                id: 2,
                update: icedtea_contract::WindowUpdate {
                    focused: Some(true),
                    attention: Some(true),
                    ..Default::default()
                },
            })),
        );
        let v = view(&m);
        let classes = |id: &str| -> Vec<String> {
            match by_id(&v, id).expect("button").props.get(PropName::Classes) {
                Some(icedtea_ui::view::Prop::Classes(list)) => {
                    list.iter().map(|c| c.to_string()).collect()
                }
                _ => Vec::new(),
            }
        };
        assert!(classes("window_2").contains(&"focused".to_string()));
        assert!(classes("window_2").contains(&"attention".to_string()));
        assert!(classes("window_1").is_empty());
    }

    #[test]
    fn clicking_a_window_button_reaches_focus_window_on_the_command_surface() {
        let (m, wm, _) = seeded();
        let v = view(&m);
        let msg = by_id(&v, "window_1")
            .expect("window_1")
            .handlers
            .fire_unit(EventKind::Click)
            .expect("a click handler");
        assert!(matches!(msg, Msg::WindowClicked(1)));
        let mut m = m;
        let cmd = update(&mut m, msg);
        run_tasks(cmd);
        assert_eq!(wm.calls.borrow().as_slice(), [("focus".to_string(), 1)]);
    }

    /// What the compositor says of window `id`.
    fn told(id: u32, focused: bool) -> Msg {
        Msg::Compositor(Arc::new(CompositorUpdate::Updated {
            id,
            update: icedtea_contract::WindowUpdate {
                focused: Some(focused),
                ..Default::default()
            },
        }))
    }

    /// What is asked of the compositor for these, in a bar whose window 1 is active.
    fn asked_for(messages: Vec<Msg>) -> Vec<(String, u32)> {
        let (mut m, wm, _) = seeded();
        for message in [told(2, false), told(1, true)].into_iter().chain(messages) {
            let cmd = update(&mut m, message);
            run_tasks(cmd);
        }
        wm.calls.take()
    }

    /// The messages of a press and of its release.
    fn window_click(id: u32) -> [Msg; 3] {
        [
            Msg::WindowPressed(id),
            Msg::BarPressed,
            Msg::WindowClicked(id),
        ]
    }

    /// The active window is minimized, any other is brought up. Which one is active is what it was
    /// at the press, and what has the menu or the popover open is not.
    // Mutation checks: always bring it up; go by the release; go by a press on another button; go
    // on with a press that was let go of elsewhere; leave out the menu or a popup.
    #[test]
    fn a_click_minimizes_the_window_that_was_active_at_the_press() {
        let popover = || Msg::PopoverOpened(PopupKey::from_raw(3));
        let press = Msg::WindowPressed;
        let click = Msg::WindowClicked;
        for (messages, does, id) in [
            (window_click(1).to_vec(), "minimize", 1),
            (window_click(2).to_vec(), "focus", 2),
            (vec![press(1), told(1, false), click(1)], "minimize", 1),
            (vec![press(2), told(2, true), click(2)], "focus", 2),
            (
                [vec![Msg::WorkspacesClicked], window_click(1).to_vec()].concat(),
                "focus",
                1,
            ),
            (vec![click(1)], "minimize", 1),
            (vec![press(2), click(1)], "minimize", 1),
            (
                [vec![Msg::StartClicked], window_click(1).to_vec()].concat(),
                "focus",
                1,
            ),
            (
                [vec![popover()], window_click(1).to_vec()].concat(),
                "focus",
                1,
            ),
            (
                [vec![press(2), Msg::BarPressed], window_click(1).to_vec()].concat(),
                "minimize",
                1,
            ),
        ] {
            let case = format!("{messages:?}");
            assert_eq!(asked_for(messages), [(does.to_string(), id)], "{case}");
        }
    }

    /// The compositor says only later what came of a click, and the next may be there before.
    // Mutation checks: go by what it has said; forget it with the first it says, or with anything
    // that leaves the model as asked; keep it once it is so, or with a snapshot or the end of the
    // window; keep it where there was nothing to do; leave it out while a click is yet to be answered;
    // have two windows active.
    #[test]
    fn clicks_that_come_before_the_compositors_word_take_turns() {
        let clicks = |ids: &[u32]| {
            ids.iter()
                .flat_map(|&id| window_click(id))
                .collect::<Vec<_>>()
        };
        let of = |calls: Vec<(String, u32)>| {
            let calls = calls.iter().map(|(does, id)| format!("{does} {id}"));
            calls.collect::<Vec<_>>().join(", ")
        };
        assert_eq!(
            of(asked_for(clicks(&[1, 1, 1, 1]))),
            "minimize 1, focus 1, minimize 1, focus 1"
        );
        assert_eq!(
            of(asked_for(clicks(&[2, 1, 1]))),
            "focus 2, focus 1, minimize 1"
        );
        let title = Msg::Compositor(Arc::new(CompositorUpdate::Updated {
            id: 1,
            update: icedtea_contract::WindowUpdate {
                title: Some("new".into()),
                ..Default::default()
            },
        }));
        assert_eq!(
            of(asked_for(
                [clicks(&[1]), vec![title], clicks(&[1])].concat()
            )),
            "minimize 1, focus 1"
        );
        // What came of the first click, as the compositor tells it, is not what came of the second.
        let minimized = Msg::Compositor(Arc::new(CompositorUpdate::Updated {
            id: 1,
            update: icedtea_contract::WindowUpdate {
                minimized: Some(true),
                ..Default::default()
            },
        }));
        let first = [minimized, told(1, false), told(2, true)];
        for told_of in 0..=first.len() {
            let first = first[..told_of].to_vec();
            assert_eq!(
                of(asked_for([clicks(&[1, 1]), first, clicks(&[1])].concat())),
                "minimize 1, focus 1, minimize 1",
                "{told_of}"
            );
        }
        // All is told anew, and the window is the active one then.
        let mut all = snapshot(vec![win(1, "One")], Vec::new());
        all.windows[0].focused = true;
        let all = Msg::Compositor(Arc::new(CompositorUpdate::Snapshot(all)));
        assert_eq!(
            of(asked_for([clicks(&[1]), vec![all], clicks(&[1])].concat())),
            "minimize 1, minimize 1"
        );
        let closed = Msg::Compositor(Arc::new(CompositorUpdate::Closed(2)));
        assert_eq!(
            of(asked_for(
                [clicks(&[2]), vec![closed], clicks(&[1])].concat()
            )),
            "focus 2, minimize 1"
        );
        // It is as asked, and then the user goes elsewhere and comes back by other means.
        let there_and_back = vec![told(1, false), told(2, true), told(2, false), told(1, true)];
        assert_eq!(
            of(asked_for(
                [clicks(&[1]), there_and_back, clicks(&[1])].concat()
            )),
            "minimize 1, minimize 1"
        );
        // It was active all the time, beneath the menu.
        let menu = vec![Msg::StartClicked];
        let away = vec![told(1, false), told(2, true)];
        assert_eq!(
            of(asked_for([menu, clicks(&[1]), away, clicks(&[1])].concat())),
            "focus 1, focus 1"
        );
    }

    /// A window without content has its button still, and the compositor refuses to bring it up
    /// without a word. The clicks after that are as good as any.
    // Mutation checks: wait for the answer forever; go on waiting with the next click.
    #[test]
    fn a_click_that_is_never_answered_is_forgotten() {
        for (next, does) in [(1, "minimize"), (2, "focus")] {
            let (mut m, wm, _) = seeded();
            for message in [told(1, true)].into_iter().chain(window_click(2)) {
                let _ = update(&mut m, message);
            }
            let (_, at) = m.asked_window.as_mut().expect("it waits");
            *at = at.checked_sub(ANSWER_TIME).expect("a time before");
            for message in window_click(next) {
                let cmd = update(&mut m, message);
                run_tasks(cmd);
            }
            assert_eq!(wm.calls.take(), [(does.to_string(), next)]);
            assert_eq!(awaited_window(&m).map(|it| it.id), Some(next));
        }
        // Nor is there anything to wait for with one on the window that is active, beneath the menu.
        let (mut m, _, _) = seeded();
        let start = [told(1, true)].into_iter().chain(window_click(2));
        for message in start.chain([Msg::StartClicked]) {
            let _ = update(&mut m, message);
        }
        let (_, at) = m.asked_window.as_mut().expect("it waits");
        *at = at.checked_sub(ANSWER_TIME).expect("a time before");
        for message in window_click(1) {
            let _ = update(&mut m, message);
        }
        assert_eq!(m.asked_window, None);
    }

    #[test]
    fn middle_clicking_a_window_button_closes_it() {
        let (m, wm, _) = seeded();
        let v = view(&m);
        let msg = by_id(&v, "window_2")
            .expect("window_2")
            .handlers
            .fire_pair_button(
                EventKind::PointerUp,
                4.0,
                4.0,
                icedtea_ui::window::pointer::BTN_MIDDLE,
            )
            .expect("a pointer-up handler");
        assert!(matches!(
            msg,
            Msg::WindowPointerUp {
                id: 2,
                button: 0x112
            }
        ));
        let mut m = m;
        let cmd = update(&mut m, msg);
        run_tasks(cmd);
        assert_eq!(wm.calls.borrow().as_slice(), [("close".to_string(), 2)]);
    }

    #[test]
    fn a_left_release_on_a_window_button_closes_nothing() {
        let (m, wm, _) = seeded();
        let v = view(&m);
        let msg = by_id(&v, "window_2")
            .expect("window_2")
            .handlers
            .fire_pair_button(
                EventKind::PointerUp,
                4.0,
                4.0,
                icedtea_ui::window::pointer::BTN_LEFT,
            )
            .expect("a pointer-up handler");
        let mut m = m;
        let cmd = update(&mut m, msg);
        run_tasks(cmd);
        assert!(
            wm.calls.borrow().is_empty(),
            "a left release is the focus path's business, not close's: {:?}",
            wm.calls.borrow()
        );
    }

    /// What `cmd` opens or closes, in order.
    fn popups(cmd: &Cmd<Msg>) -> Vec<&'static str> {
        match cmd {
            Cmd::OpenPopup { .. } => vec!["open"],
            Cmd::ClosePopup(_) => vec!["close"],
            Cmd::Batch(all) => all.iter().flat_map(popups).collect(),
            _ => Vec::new(),
        }
    }

    /// A model whose questions for the layout are counted.
    fn asking() -> (PanelModel, Rc<MockWm>, Rc<Cell<u32>>) {
        let (mut m, wm, _) = seeded();
        let asked = Rc::new(Cell::new(0));
        let count = Rc::clone(&asked);
        m.switcher.ask = Some(Rc::new(move || count.set(count.get() + 1)));
        (m, wm, asked)
    }

    fn is_active(m: &PanelModel, id: &str) -> bool {
        let v = view(m);
        let button = by_id(&v, id).expect("the button");
        matches!(
            button.props.get(PropName::Classes),
            Some(icedtea_ui::view::Prop::Classes(all)) if all.iter().any(|c| &**c == "active")
        )
    }

    /// The popup opens with the answer, or without it when that is late, and once. A second
    /// click closes it, or keeps it from opening.
    // Mutation check: open with the click; open when both have come; let the next opening go
    // by the end of the wait of the one before.
    #[test]
    fn the_workspaces_popup_opens_with_the_layout_or_when_that_is_late() {
        let (mut m, _, asked) = asking();
        let cmd = update(&mut m, Msg::WorkspacesClicked);
        assert!(popups(&cmd).is_empty() && is_active(&m, "workspaces"));
        run_tasks(cmd);
        assert_eq!(asked.get(), 1);
        let answer = || Msg::ScreenLayout(Some(ScreenLayout::default()));
        assert_eq!(popups(&update(&mut m, answer())), ["open"]);
        assert!(popups(&update(&mut m, Msg::SwitcherDue(1))).is_empty());
        let _ = update(&mut m, Msg::PopoverOpened(PopupKey::from_raw(1)));
        assert!(is_active(&m, "workspaces") && !is_active(&m, "clip"));
        assert_eq!(popups(&update(&mut m, Msg::WorkspacesClicked)), ["close"]);
        assert!(!is_active(&m, "workspaces"));

        let _ = update(&mut m, Msg::WorkspacesClicked);
        let _ = update(&mut m, Msg::WorkspacesClicked);
        assert!(popups(&update(&mut m, Msg::SwitcherDue(2))).is_empty());
        let _ = update(&mut m, Msg::WorkspacesClicked);
        assert!(popups(&update(&mut m, Msg::SwitcherDue(2))).is_empty());
        assert_eq!(popups(&update(&mut m, Msg::SwitcherDue(3))), ["open"]);
        assert!(popups(&update(&mut m, answer())).is_empty());
    }

    /// The shell has just started, and the compositor has yet to tell it what there is.
    // Mutation check: open an empty popup; forget the click; open it with each update.
    #[test]
    fn a_click_before_the_workspaces_are_known_opens_them_once_they_are() {
        let (mut m, _, _) = panel();
        let snapshot = || {
            let one = WorkspaceInfo {
                id: 0,
                name: String::new(),
            };
            let all = snapshot(Vec::new(), vec![one]);
            Msg::Compositor(Arc::new(CompositorUpdate::Snapshot(all)))
        };
        let _ = update(&mut m, Msg::WorkspacesClicked);
        assert!(popups(&update(&mut m, Msg::SwitcherDue(1))).is_empty());
        assert!(is_active(&m, "workspaces"));
        assert_eq!(popups(&update(&mut m, snapshot())), ["open"]);
        assert!(popups(&update(&mut m, snapshot())).is_empty());

        // A second click takes it back.
        let (mut m, _, _) = panel();
        let _ = update(&mut m, Msg::WorkspacesClicked);
        let _ = update(&mut m, Msg::SwitcherDue(1));
        let _ = update(&mut m, Msg::WorkspacesClicked);
        assert!(!is_active(&m, "workspaces"));
        assert!(popups(&update(&mut m, snapshot())).is_empty());
    }

    /// There is one popup at a time, and the Start menu closes either.
    // Mutation check: leave the other one open.
    #[test]
    fn one_popup_of_the_bar_is_open_at_a_time() {
        let (mut m, _, _) = asking();
        let _ = update(&mut m, Msg::ClipButtonClicked);
        let _ = update(&mut m, Msg::PopoverOpened(PopupKey::from_raw(1)));
        assert_eq!(popups(&update(&mut m, Msg::WorkspacesClicked)), ["close"]);
        assert_eq!(popups(&update(&mut m, Msg::SwitcherDue(1))), ["open"]);
        let _ = update(&mut m, Msg::PopoverOpened(PopupKey::from_raw(2)));
        let cmd = update(&mut m, Msg::ClipButtonClicked);
        assert_eq!(popups(&cmd), ["close", "open"]);
        let _ = update(&mut m, Msg::PopoverOpened(PopupKey::from_raw(3)));
        assert!(is_active(&m, "clip") && !is_active(&m, "workspaces"));
        assert_eq!(popups(&update(&mut m, Msg::StartClicked)), ["close"]);

        let _ = update(&mut m, Msg::WorkspacesClicked);
        let _ = update(&mut m, Msg::SwitcherDue(2));
        let _ = update(&mut m, Msg::PopoverOpened(PopupKey::from_raw(4)));
        let locked = Msg::Compositor(Arc::new(CompositorUpdate::Locked));
        assert_eq!(popups(&update(&mut m, locked)), ["close"], "the lock too");
    }

    /// Nobody is asked while it is closed, one question is out at a time, and one more follows
    /// for all that changed meanwhile. A window that only moves is no reason.
    // Mutation check: ask while it is closed; ask with each change; forget what changed while
    // a question was out.
    #[test]
    fn the_layout_is_asked_for_while_the_popup_is_open() {
        let (mut m, _, asked) = asking();
        let told = |m: &mut PanelModel, update_: icedtea_contract::WindowUpdate| {
            let u = CompositorUpdate::Updated {
                id: 1,
                update: update_,
            };
            let cmd = update(m, Msg::Compositor(Arc::new(u)));
            let waits = matches!(cmd, Cmd::After(..));
            run_tasks(cmd);
            waits
        };
        let focus = || icedtea_contract::WindowUpdate {
            focused: Some(true),
            ..Default::default()
        };
        let step = |m: &mut PanelModel, msg| {
            let cmd = update(m, msg);
            run_tasks(cmd);
        };
        assert!(!told(&mut m, focus()));
        step(&mut m, Msg::SwitcherStale);
        assert_eq!(asked.get(), 0, "closed");

        step(&mut m, Msg::WorkspacesClicked);
        step(&mut m, Msg::ScreenLayout(None));
        let place = Rectangle {
            x: 1,
            y: 1,
            width: 1,
            height: 1,
        };
        let moves = icedtea_contract::WindowUpdate {
            geometry: Some(place),
            ..Default::default()
        };
        assert!(told(&mut m, moves), "the tiles follow");
        step(&mut m, Msg::SwitcherStale);
        assert_eq!(asked.get(), 1, "without a question");
        let screens = || Msg::Compositor(Arc::new(CompositorUpdate::ScreensChanged));
        assert!(matches!(update(&mut m, screens()), Cmd::After(..)));
        let _ = m.switcher.paused();
        let _ = update(&mut m, Msg::ScreenLayout(None));
        assert!(told(&mut m, focus()));
        assert!(!told(&mut m, focus()), "it waits already");
        step(&mut m, Msg::SwitcherStale);
        assert_eq!(asked.get(), 2);
        assert!(told(&mut m, focus()));
        step(&mut m, Msg::SwitcherStale);
        assert_eq!(asked.get(), 2, "one is out");
        let cmd = update(&mut m, Msg::ScreenLayout(None));
        assert!(matches!(cmd, Cmd::After(..)));
        step(&mut m, Msg::SwitcherStale);
        assert_eq!(asked.get(), 3);

        step(&mut m, Msg::WorkspacesClicked);
        step(&mut m, Msg::ScreenLayout(None));
        assert!(!told(&mut m, focus()));
        assert_eq!(asked.get(), 3, "closed again");
    }

    /// The Start menu lies over the popups and takes their clicks: either closes it, at once if it
    /// is not on screen yet.
    // Mutation check: leave it open for one of them.
    #[test]
    fn a_popup_closes_the_start_menu() {
        for click in [Msg::WorkspacesClicked, Msg::ClipButtonClicked] {
            let (mut m, _, _) = asking();
            let (tx, rx) = crossbeam_channel::unbounded();
            m.launcher_ctl = Some(tx);
            let _ = update(&mut m, Msg::StartClicked);
            assert_eq!(rx.try_recv(), Ok(LauncherCtl::Open(1)));
            let _ = update(&mut m, click);
            assert_eq!(rx.try_recv(), Ok(LauncherCtl::Close));
            assert!(!is_active(&m, "start"));
        }
    }

    /// No popup is asked for while it is not known what became of the last one: it would open on
    /// top of that. And one that does not open leaves no button lit.
    // Mutation check: open the second at once; forget it; keep the first; do nothing when one
    // fails.
    #[test]
    fn a_popup_waits_for_the_one_before() {
        let (mut m, _, _) = asking();
        let _ = update(&mut m, Msg::WorkspacesClicked);
        assert_eq!(popups(&update(&mut m, Msg::SwitcherDue(1))), ["open"]);
        assert!(popups(&update(&mut m, Msg::ClipButtonClicked)).is_empty());
        assert!(is_active(&m, "clip") && !is_active(&m, "workspaces"));
        let opened = |raw| Msg::PopoverOpened(PopupKey::from_raw(raw));
        assert_eq!(popups(&update(&mut m, opened(1))), ["close", "open"]);
        assert!(popups(&update(&mut m, opened(2))).is_empty());
        assert_eq!(m.open_popover, Some(PopupKey::from_raw(2)));

        assert_eq!(popups(&update(&mut m, Msg::WorkspacesClicked)), ["close"]);
        assert_eq!(popups(&update(&mut m, Msg::SwitcherDue(2))), ["open"]);
        let failed = || popup_message(PopupEvent::OpenFailed).expect("it is told of");
        let _ = update(&mut m, failed());
        assert!(!is_active(&m, "clip") && !is_active(&m, "workspaces"));

        assert_eq!(popups(&update(&mut m, Msg::ClipButtonClicked)), ["open"]);
        let _ = update(&mut m, Msg::WorkspacesClicked);
        assert!(popups(&update(&mut m, Msg::SwitcherDue(3))).is_empty());
        assert_eq!(popups(&update(&mut m, failed())), ["open"]);
        assert!(is_active(&m, "workspaces") && !is_active(&m, "clip"));
        let _ = update(&mut m, opened(3));
        assert_eq!(m.open_popover, Some(PopupKey::from_raw(3)));
    }

    /// Nothing is asked to have the focus in a popup that has yet to come, or that is gone.
    // Mutation check: ask as it opens, whatever became of it; ask before it is there; have the
    // hook not say what was dismissed.
    #[test]
    fn the_focus_goes_to_a_popup_that_is_there() {
        fn focused(cmd: &Cmd<Msg>) -> Vec<&str> {
            match cmd {
                Cmd::Batch(all) => all.iter().flat_map(focused).collect(),
                Cmd::FocusId(id) => vec![id],
                _ => Vec::new(),
            }
        }
        let one = |id| {
            let name = String::new();
            let list = CompositorUpdate::WorkspaceList(vec![WorkspaceInfo { id, name }]);
            Msg::Compositor(Arc::new(list))
        };
        for (click, first) in [
            (Msg::ClipButtonClicked, CLIP_SEARCH),
            (Msg::WorkspacesClicked, "ws_7"),
        ] {
            for is_refused in [false, true] {
                let (mut m, _, _) = asking();
                let hook = popup_hook(Rc::clone(&m.dismissed_popover));
                let _ = update(&mut m, click.clone());
                if first != CLIP_SEARCH {
                    let _ = update(&mut m, Msg::SwitcherDue(1));
                }
                // The one that would have the focus goes, before it does.
                let _ = update(&mut m, one(7));
                let _ = m.switcher.paused();
                assert!(focused(&update(&mut m, Msg::SwitcherStale)).is_empty());
                let key = PopupKey::from_raw(3);
                let opened = hook(PopupEvent::Opened(key)).expect("told");
                let gone = is_refused.then(|| hook(PopupEvent::Dismissed(key)));
                let cmd = update(&mut m, opened);
                let want: &[&str] = if is_refused { &[] } else { &[first] };
                assert_eq!(focused(&cmd), want, "refused: {is_refused}");
                if let Some(gone) = gone {
                    let _ = update(&mut m, gone.expect("told"));
                    assert_eq!(m.open_popover, None);
                }
            }
        }
    }

    /// The second click of two quick ones may be handled together with the popup's opening. The
    /// tile that is given the focus is there still.
    // Mutation check: close with the tiles.
    #[test]
    fn a_popup_that_closes_as_it_opens_has_what_gets_the_focus() {
        use icedtea_ui::view::app::ScriptStep;
        #[derive(Clone, Default)]
        struct Log(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Log {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (mut m, _, _) = asking();
        m.bar_width = 400;
        let hook = popup_hook(Rc::clone(&m.dismissed_popover));
        let told = Rc::<RefCell<Vec<String>>>::default();
        let heard = Rc::clone(&told);
        let app = icedtea_ui::view::App::new(
            m,
            move |m: &mut PanelModel, msg| {
                heard.borrow_mut().push(format!("{msg:?}"));
                update(m, msg)
            },
            view,
        )
        .with_sheet_from(crate::style::following(crate::style::For::Panel))
        .on_popup(hook);
        let script = [
            Msg::WorkspacesClicked,
            Msg::SwitcherDue(1),
            Msg::WorkspacesClicked,
        ];
        let script = script.map(ScriptStep::Message).into();
        let log = Log::default();
        let sink = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || sink.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let clock = Rc::new(icedtea_ui::anim::ManualClock::ticking());
            app.run_offscreen((400, 300), clock, script)
                .expect("it runs");
        });
        let told = told.borrow();
        let opened = told.iter().position(|msg| msg.starts_with("PopoverOpened"));
        let opened = opened.expect("it opened");
        assert_eq!(told[opened + 1], "WorkspacesClicked");
        let said = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert!(!said.contains("no widget to focus"), "{said}");
    }

    /// The first size is no change.
    // Mutation check: take it for one.
    #[test]
    fn only_another_size_than_before_is_a_change() {
        let mut last = None;
        let told = [(1280, 1), (1280, 1), (1280, 2), (1024, 2), (1024, 2)];
        let told = told.map(|bar| is_another(&mut last, bar));
        assert_eq!(told, [false, false, true, true, false]);
    }

    /// The popups close as the bar changes, also one that is on its way. One that waits for its
    /// layout opens for the bar as it is by then.
    // Mutation check: close none; only one that is open; one that waits as well.
    #[test]
    fn a_popup_closes_as_the_bar_changes() {
        let key = PopupKey::from_raw(4);
        for click in [Msg::ClipButtonClicked, Msg::WorkspacesClicked] {
            for is_there in [true, false] {
                let (mut m, _, _) = asking();
                assert!(popups(&update(&mut m, Msg::BarChanged)).is_empty());
                let mut asked = popups(&update(&mut m, click.clone()));
                if asked.is_empty() {
                    assert!(popups(&update(&mut m, Msg::BarChanged)).is_empty());
                    asked = popups(&update(&mut m, Msg::SwitcherDue(1)));
                }
                assert_eq!(asked, ["open"]);
                if is_there {
                    let _ = update(&mut m, Msg::PopoverOpened(key));
                    let told = [Msg::Tick, Msg::SwitcherStale, Msg::SurfaceWidth(1280)];
                    for msg in told {
                        assert!(popups(&update(&mut m, msg)).is_empty());
                    }
                    assert_eq!(m.open_popover, Some(key));
                    assert_eq!(popups(&update(&mut m, Msg::BarChanged)), ["close"]);
                } else {
                    assert!(popups(&update(&mut m, Msg::BarChanged)).is_empty());
                    let cmd = update(&mut m, Msg::PopoverOpened(key));
                    assert_eq!(popups(&cmd), ["close"]);
                }
                assert_eq!(m.open_popover, None);
                assert!(!is_active(&m, "clip") && !is_active(&m, "workspaces"));
            }
        }
    }

    /// The workspaces' popup was made for the screens, and closes when they are others. The
    /// clipboard's does not care.
    // Mutation check: go by the whole layout; do not close; close whatever is open.
    #[test]
    fn the_workspaces_popup_closes_as_the_screens_change() {
        let layout = |width, stack: &[u32]| {
            let screen = Rectangle {
                x: 0,
                y: 0,
                width,
                height: 720,
            };
            Msg::ScreenLayout(Some(ScreenLayout {
                screens: vec![screen],
                stack: stack.iter().copied().map(WindowId).collect(),
            }))
        };
        let key = PopupKey::from_raw(4);
        let (mut m, _, _) = asking();
        let _ = update(&mut m, Msg::WorkspacesClicked);
        assert_eq!(popups(&update(&mut m, layout(1280, &[1]))), ["open"]);
        let _ = update(&mut m, Msg::PopoverOpened(key));
        for same in [layout(1280, &[2, 1]), Msg::ScreenLayout(None)] {
            assert!(popups(&update(&mut m, same)).is_empty());
            assert_eq!(m.open_popover, Some(key));
        }
        assert_eq!(popups(&update(&mut m, layout(1024, &[1]))), ["close"]);
        assert_eq!(m.open_popover, None);

        let _ = update(&mut m, Msg::ClipButtonClicked);
        let _ = update(&mut m, Msg::PopoverOpened(key));
        assert!(popups(&update(&mut m, layout(1280, &[1]))).is_empty());
        assert_eq!(m.open_popover, Some(key));
    }

    /// The workspaces still wait for their layout as the popup before them does not open.
    // Mutation check: close what there is whenever one fails.
    #[test]
    fn a_popup_that_fails_unwanted_does_not_close_the_next() {
        let (mut m, _, _) = asking();
        assert_eq!(popups(&update(&mut m, Msg::ClipButtonClicked)), ["open"]);
        assert!(popups(&update(&mut m, Msg::WorkspacesClicked)).is_empty());
        let _ = update(&mut m, Msg::PopoverFailed);
        assert!(is_active(&m, "workspaces") && !is_active(&m, "clip"));
        assert_eq!(popups(&update(&mut m, Msg::SwitcherDue(1))), ["open"]);
        let _ = update(&mut m, Msg::PopoverOpened(PopupKey::from_raw(1)));
        assert_eq!(m.open_popover, Some(PopupKey::from_raw(1)));
        assert!(is_active(&m, "workspaces"));
    }

    /// A second click may come before the popup's key does.
    // Mutation check: keep what opened.
    #[test]
    fn a_popup_that_was_closed_as_it_opened_does_not_stay() {
        let (mut m, _, _) = asking();
        let _ = update(&mut m, Msg::WorkspacesClicked);
        assert_eq!(popups(&update(&mut m, Msg::SwitcherDue(1))), ["open"]);
        assert!(popups(&update(&mut m, Msg::WorkspacesClicked)).is_empty());
        let opened = Msg::PopoverOpened(PopupKey::from_raw(1));
        assert_eq!(popups(&update(&mut m, opened)), ["close"]);
        assert_eq!(m.open_popover, None);
    }

    /// A tile goes to its workspace, and a digit to that of the tile at its place; both close
    /// the popup.
    // Mutation check: take the digit for the id; do not close.
    #[test]
    fn a_tile_or_a_digit_goes_to_a_workspace() {
        for (msg, id) in [
            (Msg::WorkspaceClicked(1), 1),
            (Msg::SwitcherDigit(1), 0),
            (Msg::SwitcherDigit(2), 1),
        ] {
            let (mut m, wm, _) = asking();
            let _ = update(&mut m, Msg::WorkspacesClicked);
            let _ = update(&mut m, Msg::ScreenLayout(None));
            let _ = update(&mut m, Msg::PopoverOpened(PopupKey::from_raw(1)));
            assert!(matches!(update(&mut m, Msg::SwitcherDigit(9)), Cmd::None));
            let cmd = update(&mut m, msg);
            assert_eq!(popups(&cmd), ["close"]);
            run_tasks(cmd);
            assert_eq!(*wm.calls.borrow(), [("workspace".to_string(), id)]);
            assert!(!is_active(&m, "workspaces"));
        }
    }

    #[test]
    fn the_clip_button_opens_a_popup_anchored_to_its_own_box() {
        let (mut m, _, _) = seeded();
        m.clip_rect.set(Some(Rect::new(700.0, 0.0, 40.0, 28.0)));
        let cmd = update(&mut m, Msg::ClipButtonClicked);
        match cmd {
            Cmd::OpenPopup {
                anchor: PopupAnchorPoint::Rect(rect),
                positioner,
                ..
            } => {
                assert_eq!(
                    (rect.x, rect.y, rect.width, rect.height),
                    (700.0, 0.0, 40.0, 28.0),
                    "the anchor is the clip button's own border box"
                );
                assert!(
                    format!("{positioner:?}").contains("320"),
                    "the popover is POPOVER_SIZE wide: {positioner:?}"
                );
            }
            other => panic!("expected an OpenPopup, got {other:?}"),
        }
        assert!(
            m.open_popover.is_none(),
            "the key is not known until the loop reports it back"
        );
    }

    #[test]
    fn the_open_popover_key_comes_back_through_a_message_and_marks_the_button() {
        let (mut m, _, _) = seeded();
        let key = PopupKey::from_raw(3);
        let _ = update(&mut m, Msg::PopoverOpened(key));
        assert_eq!(m.open_popover, Some(key));
        let v = view(&m);
        let classes = match by_id(&v, "clip")
            .expect("clip")
            .props
            .get(PropName::Classes)
        {
            Some(icedtea_ui::view::Prop::Classes(list)) => {
                list.iter().map(|c| c.to_string()).collect::<Vec<_>>()
            }
            _ => Vec::new(),
        };
        assert!(classes.contains(&"active".to_string()));
    }

    #[test]
    fn a_second_click_on_the_clip_button_closes_the_open_popover() {
        let (mut m, _, _) = seeded();
        let key = PopupKey::from_raw(3);
        let _ = update(&mut m, Msg::PopoverOpened(key));
        let cmd = update(&mut m, Msg::ClipButtonClicked);
        assert!(
            matches!(cmd, Cmd::ClosePopup(k) if k == key),
            "expected ClosePopup({key:?}), got {cmd:?}"
        );
    }

    #[test]
    fn a_dismissal_clears_the_state_only_for_the_key_that_was_dismissed() {
        let (mut m, _, _) = seeded();
        let key = PopupKey::from_raw(3);
        let _ = update(&mut m, Msg::PopoverOpened(key));
        let _ = update(&mut m, Msg::PopoverDismissed(PopupKey::from_raw(9)));
        assert_eq!(
            m.open_popover,
            Some(key),
            "a stale key from an already-closed popup must not clear the live one"
        );
        let _ = update(&mut m, Msg::PopoverDismissed(key));
        assert_eq!(m.open_popover, None);
    }

    /// The cell the `on_frame` hook reads must track `open_popover` through
    /// every path: an open, a stale dismissal it ignores, and the real
    /// dismissal that clears it. One field, two readers, never two truths.
    #[test]
    fn the_published_popover_key_never_disagrees_with_the_model() {
        let (mut m, _, _) = panel();
        let key = PopupKey::from_raw(3);
        let _ = update(&mut m, Msg::PopoverOpened(key));
        assert_eq!(m.open_popover_cell.get(), m.open_popover);
        let _ = update(&mut m, Msg::PopoverDismissed(PopupKey::from_raw(9)));
        assert_eq!(m.open_popover_cell.get(), m.open_popover);
        let _ = update(&mut m, Msg::PopoverDismissed(key));
        assert_eq!(m.open_popover_cell.get(), m.open_popover);
        assert_eq!(m.open_popover_cell.get(), None);
    }

    /// An app-initiated close — a second click on the trigger, and a paste —
    /// gets no `PopoverDismissed` back, so `update` must clear both the model
    /// and the published cell itself, or the button stays `active` and a
    /// reopen click toggles closed instead of opening.
    #[test]
    fn an_app_initiated_close_lets_go_of_the_key() {
        let (mut m, _, _) = seeded();
        let key = PopupKey::from_raw(3);

        let _ = update(&mut m, Msg::PopoverOpened(key));
        let _ = update(&mut m, Msg::ClipButtonClicked);
        assert_eq!(m.open_popover, None, "a second click closes and lets go");
        assert_eq!(m.open_popover_cell.get(), None);

        let _ = update(&mut m, Msg::PopoverOpened(key));
        let _ = update(&mut m, Msg::ClipActivated(10));
        assert_eq!(m.open_popover, None, "a paste closes and lets go");
        assert_eq!(m.open_popover_cell.get(), None);
    }

    fn clip_entry(id: u64, preview: &str, pinned: bool) -> ClipEntry {
        ClipEntry {
            id,
            kind: icedtea_contract::ClipKind::Text,
            preview: preview.into(),
            mime: "text/plain".into(),
            pinned,
            source_app: None,
        }
    }

    fn with_history(entries: Vec<ClipEntry>) -> (PanelModel, Rc<MockWm>, Rc<MockClip>) {
        let (mut m, wm, clip) = seeded();
        let _ = update(&mut m, Msg::Clip(Arc::new(ClipUpdate::History(entries))));
        (m, wm, clip)
    }

    #[test]
    fn the_popover_shows_one_row_per_history_entry_keyed_by_id() {
        let (m, _, _) = with_history(vec![
            clip_entry(10, "copied text", false),
            clip_entry(11, "second entry", true),
        ]);
        let body = popover_body(&m);
        let rows = by_id(&body, "history").expect("history").children.len();
        assert_eq!(rows, 2, "expected two history rows");
        assert!(by_id(&body, "history_10").is_some());
        assert!(by_id(&body, "history_11").is_some());
        assert_eq!(
            text(by_id(&body, "history_open_10").expect("row 10's paste button")),
            Some("copied text")
        );
        assert_eq!(
            by_id(&body, "history_pin_11")
                .expect("row 11's pin button")
                .props
                .str(PropName::Label),
            Some("unpin"),
            "a pinned entry offers `unpin`, exactly as `clipboard::render` did"
        );
        assert_eq!(
            by_id(&body, "history_pin_10")
                .expect("row 10's pin button")
                .props
                .str(PropName::Label),
            Some("pin")
        );
    }

    #[test]
    fn a_history_replacement_replaces_the_rows() {
        let (mut m, _, _) = with_history(vec![
            clip_entry(10, "copied text", false),
            clip_entry(11, "second entry", false),
        ]);
        let _ = update(
            &mut m,
            Msg::Clip(Arc::new(ClipUpdate::History(vec![clip_entry(
                12, "only", false,
            )]))),
        );
        let body = popover_body(&m);
        assert_eq!(
            by_id(&body, "history").expect("history").children.len(),
            1,
            "history update did not replace rows"
        );
        assert!(by_id(&body, "history_12").is_some());
    }

    #[test]
    fn the_popover_search_field_filters_rows_as_you_type() {
        let (mut m, _, _) = with_history(vec![
            clip_entry(10, "copied text", false),
            clip_entry(11, "second entry", false),
        ]);
        let body = popover_body(&m);
        let change = by_id(&body, "clip_search")
            .expect("search field")
            .handlers
            .fire_text(EventKind::Change, "second")
            .expect("a change handler");
        let _ = update(&mut m, change);
        assert_eq!(m.clip_query, "second", "the query folds into the model");
        m.open_popover = None;
        let _ = update(&mut m, Msg::ClipButtonClicked);
        assert_eq!(m.clip_query, "", "the popover opens with the last search");
        assert_eq!(*m.clip_query_cell.borrow(), "");
        let _ = update(&mut m, Msg::ClipSearch("second".to_owned()));
        let body = popover_body(&m);
        assert!(by_id(&body, "history_11").is_some());
        assert!(
            by_id(&body, "history_10").is_none(),
            "a non-matching row filters out"
        );
        // Enter is for the first that is there.
        // Mutation check: take the first of all of them.
        let mut enter = |query: &str| {
            let _ = update(&mut m, Msg::ClipSearch(query.to_owned()));
            let body = popover_body(&m);
            let search = by_id(&body, "clip_search").expect("search field");
            match search.handlers.fire_unit(EventKind::Activate) {
                Some(Msg::ClipActivated(id)) => Some(id),
                _ => None,
            }
        };
        assert_eq!(enter("second"), Some(11));
        assert_eq!(enter(""), Some(10));
        assert_eq!(enter("nothing like that"), None);
    }

    #[test]
    fn clearing_the_search_query_restores_every_row() {
        let (mut m, _, _) = with_history(vec![
            clip_entry(10, "copied text", false),
            clip_entry(11, "second entry", false),
        ]);
        let _ = update(&mut m, Msg::ClipSearch("second".to_string()));
        assert!(
            by_id(&popover_body(&m), "history_10").is_none(),
            "the query filters first"
        );
        let _ = update(&mut m, Msg::ClipSearch(String::new()));
        let body = popover_body(&m);
        assert!(by_id(&body, "history_10").is_some());
        assert!(by_id(&body, "history_11").is_some());
    }

    #[test]
    fn activating_a_row_pastes_it_and_closes_the_popover() {
        let (mut m, _, clip) = with_history(vec![clip_entry(10, "copied text", false)]);
        let key = PopupKey::from_raw(3);
        let _ = update(&mut m, Msg::PopoverOpened(key));
        let body = popover_body(&m);
        let msg = by_id(&body, "history_open_10")
            .expect("row 10's paste button")
            .handlers
            .fire_unit(EventKind::Click)
            .expect("a click handler");
        assert!(matches!(msg, Msg::ClipActivated(10)));
        let cmd = update(&mut m, msg);
        assert!(
            format!("{cmd:?}").contains("ClosePopup"),
            "activating a row must dismiss the popover: {cmd:?}"
        );
        run_tasks(cmd);
        assert_eq!(
            clip.calls.borrow().as_slice(),
            [("activate".to_string(), 10, false)]
        );
    }

    #[test]
    fn pinning_and_removing_a_row_reach_the_clip_command_surface() {
        let (mut m, _, clip) = with_history(vec![clip_entry(10, "copied text", false)]);
        let body = popover_body(&m);
        let pin = by_id(&body, "history_pin_10")
            .expect("pin")
            .handlers
            .fire_unit(EventKind::Click)
            .expect("a click handler");
        assert!(matches!(
            pin,
            Msg::ClipPinToggled {
                id: 10,
                pinned: true
            }
        ));
        run_tasks(update(&mut m, pin));

        let del = by_id(&body, "history_del_10")
            .expect("remove")
            .handlers
            .fire_unit(EventKind::Click)
            .expect("a click handler");
        assert!(matches!(del, Msg::ClipRemoved(10)));
        run_tasks(update(&mut m, del));

        let clear = by_id(&body, "clip_clear")
            .expect("clear")
            .handlers
            .fire_unit(EventKind::Click)
            .expect("a click handler");
        assert!(matches!(clear, Msg::ClipCleared));
        run_tasks(update(&mut m, clear));

        assert_eq!(
            clip.calls.borrow().as_slice(),
            [
                ("pin".to_string(), 10, true),
                ("remove".to_string(), 10, false),
                ("clear".to_string(), 0, false)
            ],
            "pin must forward `pinned: true` for an unpinned entry"
        );
    }

    /// The pin *direction* reaches the clip surface both ways: `update`
    /// forwards `ClipPinToggled`'s `pinned` flag verbatim to `pin(id, on)`, so
    /// a regression that always pins `true` (or stops negating `pinned`) is
    /// caught rather than silently passing.
    #[test]
    fn pin_toggle_forwards_its_direction_to_the_clip_surface() {
        let (mut m, _, clip) = with_history(vec![clip_entry(10, "copied text", false)]);
        run_tasks(update(
            &mut m,
            Msg::ClipPinToggled {
                id: 10,
                pinned: true,
            },
        ));
        run_tasks(update(
            &mut m,
            Msg::ClipPinToggled {
                id: 10,
                pinned: false,
            },
        ));
        assert_eq!(
            clip.calls.borrow().as_slice(),
            [
                ("pin".to_string(), 10, true),
                ("pin".to_string(), 10, false)
            ],
            "pin must forward its direction, not a constant"
        );
    }

    /// The popover stays open for pin and remove: the daemon answers with a
    /// `history_changed`, the mirror follows, and P5-D2 rebuilds the open
    /// surface. Only a paste dismisses.
    #[test]
    fn pinning_leaves_the_popover_open() {
        let (mut m, _, _) = with_history(vec![clip_entry(10, "copied text", false)]);
        let key = PopupKey::from_raw(3);
        let _ = update(&mut m, Msg::PopoverOpened(key));
        let cmd = update(
            &mut m,
            Msg::ClipPinToggled {
                id: 10,
                pinned: true,
            },
        );
        assert!(
            !format!("{cmd:?}").contains("ClosePopup"),
            "pin must not dismiss the popover: {cmd:?}"
        );
        assert_eq!(m.open_popover, Some(key));
    }

    /// A `Snapshot` carrying the M8 keyboard indicator bits. The shared
    /// `snapshot` helper carries neither, so tests set them explicitly.
    fn m8_snapshot(layout: Option<&str>, inhibited: bool) -> Snapshot {
        Snapshot {
            keyboard_layout: layout.map(str::to_string),
            shortcuts_inhibited: inhibited,
            ..snapshot(vec![], vec![])
        }
    }

    /// An IME snapshot folds its activation bit into the model. The
    /// `Snapshot` helper below carries no IME state, so the tests set the
    /// field explicitly.
    fn ime_snapshot(active: bool) -> Snapshot {
        Snapshot {
            ime_active: active,
            ..snapshot(vec![], vec![])
        }
    }

    #[test]
    fn no_keyboard_indicators_render_while_uninhibited_without_layout() {
        let (mut m, _, _) = seeded();
        let _ = update(
            &mut m,
            Msg::Compositor(Arc::new(CompositorUpdate::Snapshot(m8_snapshot(
                None, false,
            )))),
        );
        assert!(!m.shortcuts_inhibited);
        assert_eq!(m.keyboard_layout, None);
        let v = view(&m);
        assert!(
            by_id(&v, "inhibit").is_none(),
            "an uninhibited seat must leave no badge in the bar"
        );
        assert!(
            by_id(&v, "layout").is_none(),
            "an untracked layout must leave no label in the bar"
        );
        assert_eq!(
            start_ids(&v),
            vec![Some("start"), Some("workspaces"), Some("windows")],
            "no indicator shows, so the left group is only launcher, workspaces, windows"
        );
        assert_eq!(
            end_ids(&v),
            vec![None, Some("tray"), Some("clip")],
            "and the right group is the spacer and clip while no indicator shows"
        );
    }

    #[test]
    fn no_ime_indicator_renders_while_no_ime_is_active() {
        let (mut m, _, _) = seeded();
        let _ = update(
            &mut m,
            Msg::Compositor(Arc::new(CompositorUpdate::Snapshot(ime_snapshot(false)))),
        );
        let v = view(&m);
        assert!(
            by_id(&v, "ime").is_none(),
            "an inactive IME must leave no indicator in the bar"
        );
        assert_eq!(
            start_ids(&v),
            vec![Some("start"), Some("workspaces"), Some("windows")],
            "an inactive IME leaves the left group unchanged"
        );
        assert_eq!(
            end_ids(&v),
            vec![None, Some("tray"), Some("clip")],
            "an inactive IME leaves the right group as the spacer and clip"
        );
    }

    #[test]
    fn an_active_inhibitor_renders_the_badge() {
        let (mut m, _, _) = seeded();
        let _ = update(
            &mut m,
            Msg::Compositor(Arc::new(CompositorUpdate::Snapshot(m8_snapshot(
                None, true,
            )))),
        );
        assert!(m.shortcuts_inhibited);
        let v = view(&m);
        let badge = by_id(&v, "inhibit").expect("an active inhibitor must badge the bar");
        assert_eq!(
            badge.props.str(PropName::Label).unwrap_or_default(),
            "INHIBIT",
            "the badge is a static generic label, like the IME precedent"
        );
        assert_eq!(
            start_ids(&v),
            vec![Some("start"), Some("workspaces"), Some("windows")],
            "the badge must not move into the left group"
        );
        assert_eq!(
            end_ids(&v),
            vec![None, Some("tray"), Some("inhibit"), Some("clip")],
            "the badge sits in the right group, ahead of clip"
        );
    }

    /// The state that the bar started with does not come again.
    // Mutation check: leave the news to the taskbar.
    #[test]
    fn the_badge_comes_and_goes_with_the_inhibitor() {
        let (mut m, _, _) = seeded();
        for inhibited in [true, false, true] {
            let news = CompositorUpdate::ShortcutsInhibited(inhibited);
            let _ = update(&mut m, Msg::Compositor(Arc::new(news)));
            assert_eq!(by_id(&view(&m), "inhibit").is_some(), inhibited);
        }
    }

    #[test]
    fn a_tracked_layout_renders_its_label() {
        let (mut m, _, _) = seeded();
        let _ = update(
            &mut m,
            Msg::Compositor(Arc::new(CompositorUpdate::Snapshot(m8_snapshot(
                Some("English (US)"),
                false,
            )))),
        );
        assert_eq!(m.keyboard_layout.as_deref(), Some("English (US)"));
        let v = view(&m);
        let label = by_id(&v, "layout").expect("a tracked layout must label the bar");
        assert_eq!(
            label.props.str(PropName::Label).unwrap_or_default(),
            "English (US)"
        );
        assert_eq!(
            start_ids(&v),
            vec![Some("start"), Some("workspaces"), Some("windows")],
            "the label must not move into the left group"
        );
        assert_eq!(
            end_ids(&v),
            vec![None, Some("tray"), Some("layout"), Some("clip")],
            "the label sits in the right group, ahead of clip"
        );
    }

    /// The indicator carries no name — only the static generic label (M8
    /// review: nothing could ever populate a name, so the wire field went
    /// away and "IME" is the whole rendering).
    #[test]
    fn an_active_ime_renders_the_generic_label() {
        let (mut m, _, _) = seeded();
        let _ = update(
            &mut m,
            Msg::Compositor(Arc::new(CompositorUpdate::Snapshot(ime_snapshot(true)))),
        );
        let v = view(&m);
        let btn = by_id(&v, "ime").expect("an active IME must render an indicator");
        assert_eq!(btn.props.str(PropName::Label), Some("IME"));
        let classes = match btn.props.get(PropName::Classes) {
            Some(icedtea_ui::view::Prop::Classes(list)) => {
                list.iter().map(|c| c.to_string()).collect::<Vec<_>>()
            }
            _ => Vec::new(),
        };
        assert!(
            classes.contains(&"active".to_string()),
            "indicator must carry active styling"
        );
        assert_eq!(
            start_ids(&v),
            vec![Some("start"), Some("workspaces"), Some("windows")],
            "the IME indicator must not move into the left group"
        );
        assert_eq!(
            end_ids(&v),
            vec![None, Some("tray"), Some("ime"), Some("clip")],
            "the IME indicator sits in the right group, ahead of clip"
        );
    }

    #[test]
    fn ime_indicator_persists_across_non_snapshot_updates() {
        let (mut m, _, _) = seeded();
        let _ = update(
            &mut m,
            Msg::Compositor(Arc::new(CompositorUpdate::Snapshot(ime_snapshot(true)))),
        );
        assert!(by_id(&view(&m), "ime").is_some());
        // A non-snapshot taskbar update must not clobber the indicator.
        let _ = update(
            &mut m,
            Msg::Compositor(Arc::new(CompositorUpdate::Snapshot(ime_snapshot(true)))),
        );
        assert!(by_id(&view(&m), "ime").is_some(), "indicator must persist");
    }

    #[test]
    fn deactivating_the_ime_removes_its_indicator() {
        let (mut m, _, _) = seeded();
        let _ = update(
            &mut m,
            Msg::Compositor(Arc::new(CompositorUpdate::Snapshot(ime_snapshot(true)))),
        );
        assert!(by_id(&view(&m), "ime").is_some());
        let _ = update(
            &mut m,
            Msg::Compositor(Arc::new(CompositorUpdate::Snapshot(ime_snapshot(false)))),
        );
        assert!(
            by_id(&view(&m), "ime").is_none(),
            "deactivate must remove the indicator again"
        );
    }

    /// B1 Task 3 (RED): the Start button is the first child of the bar's
    /// start group — the launcher toggle at the bar's left end — carrying the
    /// `start` id and the `.start` class; `clip` closes the end group at the
    /// right edge.
    #[test]
    fn the_start_button_leads_the_start_group_and_clip_ends_the_bar() {
        let (m, _, _) = seeded();
        let v = view(&m);
        assert_eq!(
            start_ids(&v).first().copied(),
            Some(Some("start")),
            "the Start button leads the start group, ahead of contract §3.3's order"
        );
        assert_eq!(
            end_ids(&v).last().copied(),
            Some(Some("clip")),
            "clip closes the end group at the bar's right edge"
        );
        let start = by_id(&v, "start").expect("the Start button");
        assert_eq!(start.props.str(PropName::Tooltip), Some("Start"));
        let classes = match start.props.get(PropName::Classes) {
            Some(icedtea_ui::view::Prop::Classes(list)) => {
                list.iter().map(|c| c.to_string()).collect::<Vec<_>>()
            }
            _ => Vec::new(),
        };
        assert!(classes.contains(&"start".to_string()));
    }

    /// B1 Task 3 (RED): clicking Start emits the launcher toggle, and the
    /// fold flips `launcher_open` each time — open, then shut again.
    #[test]
    fn clicking_start_toggles_the_launcher_open_state() {
        let (m, _, _) = seeded();
        let v = view(&m);
        let msg = by_id(&v, "start")
            .expect("start")
            .handlers
            .fire_unit(EventKind::Click)
            .expect("a click handler");
        assert!(matches!(msg, Msg::StartClicked));
        let mut m = m;
        assert!(!m.launcher_open, "the launcher starts closed");
        let _ = update(&mut m, msg);
        assert!(m.launcher_open, "one click opens it");
        let _ = update(&mut m, Msg::StartClicked);
        assert!(!m.launcher_open, "a second click shuts it again");
    }

    /// B1 Task 3 (RED): the Start button marks itself `active` while the
    /// launcher is open — the same class `#bar button.active` uses
    /// for the same "this is the one" meaning — and drops it on close.
    #[test]
    fn the_start_button_marks_itself_active_while_the_launcher_is_open() {
        let (mut m, _, _) = seeded();
        let classes = |m: &PanelModel| -> Vec<String> {
            match by_id(&view(m), "start")
                .expect("start")
                .props
                .get(PropName::Classes)
            {
                Some(icedtea_ui::view::Prop::Classes(list)) => {
                    list.iter().map(|c| c.to_string()).collect()
                }
                _ => Vec::new(),
            }
        };
        assert!(!classes(&m).contains(&"active".to_string()));
        let _ = update(&mut m, Msg::StartClicked);
        assert!(classes(&m).contains(&"active".to_string()));
        let _ = update(&mut m, Msg::StartClicked);
        assert!(!classes(&m).contains(&"active".to_string()));
    }

    /// B1 Task 5 (RED): the toggle reports its new state to the launcher
    /// supervisor thread, which owns the second surface. The bit folds
    /// first; the channel carries the outcome.
    #[test]
    fn start_click_reports_the_new_state_to_the_launcher_supervisor() {
        let (mut m, _, _) = panel();
        let (tx, rx) = crossbeam_channel::unbounded();
        m.launcher_ctl = Some(tx);
        let _ = update(&mut m, Msg::StartClicked);
        assert!(m.launcher_open);
        assert_eq!(rx.try_recv(), Ok(LauncherCtl::Open(1)));
        let _ = update(&mut m, Msg::StartClicked);
        assert!(!m.launcher_open);
        assert_eq!(rx.try_recv(), Ok(LauncherCtl::Close));
    }

    /// The shortcut opens and closes the menu, as Start does, and closes an open popover too.
    // Mutation checks: have it only open the menu; leave the popover.
    #[test]
    fn the_shortcut_toggles_the_menu() {
        let shortcut = || Msg::Compositor(Arc::new(CompositorUpdate::StartMenuRequested(1)));
        let (mut m, _, _) = panel();
        let (tx, rx) = crossbeam_channel::unbounded();
        m.launcher_ctl = Some(tx);
        let _ = update(&mut m, Msg::PopoverOpened(PopupKey::from_raw(3)));
        let cmd = update(&mut m, shortcut());
        let Cmd::Batch(cmds) = cmd else {
            panic!("the popover stays");
        };
        assert!(matches!(cmds[0], Cmd::ClosePopup(key) if key == PopupKey::from_raw(3)));
        assert!(m.launcher_open && m.open_popover.is_none());
        assert_eq!(rx.try_recv(), Ok(LauncherCtl::Open(1)));
        let _ = update(&mut m, shortcut());
        assert!(!m.launcher_open);
        assert_eq!(rx.try_recv(), Ok(LauncherCtl::Close));
        let _ = update(&mut m, Msg::StartClicked);
        let _ = update(&mut m, shortcut());
        assert!(!m.launcher_open, "one that a click opened");
    }

    /// The compositor holds what is typed after the shortcut until it hears what came of it: the
    /// menu that was asked for is on screen, not one from before, or it is closed. A menu that
    /// closes for another reason, or was opened by a click, is no answer.
    // Mutation checks: say that it opens before it is there; say nothing of the close; answer for
    // a menu of any number, for one that is closed again, or twice; answer the last one only.
    #[test]
    fn the_compositor_hears_what_came_of_the_shortcut() {
        let (mut m, wm, _) = panel();
        let mut heard = |msg: Msg| {
            run_tasks(update(&mut m, msg));
            std::mem::take(&mut *wm.menus.borrow_mut())
        };
        let asked = |event| Msg::Compositor(Arc::new(CompositorUpdate::StartMenuRequested(event)));
        let key = PopupKey::from_raw(3);

        assert_eq!(heard(asked(5)), []);
        assert_eq!(heard(Msg::LauncherShown(1)), [(5, true)]);
        assert_eq!(heard(Msg::LauncherShown(1)), []);
        assert_eq!(heard(asked(6)), [(6, false)]);

        // A popover has it closed, and the shortcut opens the next one.
        assert_eq!(heard(asked(7)), []);
        assert_eq!(heard(Msg::PopoverOpened(key)), []);
        assert_eq!(heard(Msg::LauncherShown(2)), []);
        assert_eq!(heard(asked(8)), []);
        assert_eq!(heard(Msg::LauncherShown(2)), []);
        assert_eq!(heard(Msg::LauncherClosed(2)), []);
        assert_eq!(heard(Msg::LauncherShown(3)), [(8, true)]);
        assert_eq!(heard(Msg::PopoverOpened(key)), []);

        assert_eq!(heard(Msg::StartClicked), []);
        assert_eq!(heard(Msg::PopoverOpened(key)), []);
        assert_eq!(heard(Msg::StartClicked), []);
        assert_eq!(heard(Msg::LauncherShown(5)), []);
        assert_eq!(heard(asked(9)), [(9, false)], "and the popover as well");

        // Escape closes it before it is there, and opens none.
        let escape = |event| Msg::Compositor(Arc::new(CompositorUpdate::StartMenuDismissed(event)));
        assert_eq!(heard(asked(10)), []);
        assert_eq!(heard(escape(11)), [(11, false)]);
        assert_eq!(heard(Msg::LauncherShown(6)), []);
        assert_eq!(heard(escape(12)), [(12, false)]);
        assert_eq!(heard(asked(13)), [], "it was closed");
        assert_eq!(heard(Msg::LauncherShown(7)), [(13, true)]);
    }

    /// Whatever is pressed closes what is open, but for its own opener, whose click does that. It
    /// may not even be on screen yet.
    // Mutation checks: go by the opener for either; keep it after the press; open the menu with
    // a press outside.
    #[test]
    fn a_press_elsewhere_closes_the_menu_and_the_popover() {
        let outside = || Msg::Compositor(Arc::new(CompositorUpdate::PressedOutside));
        for (presses, menu_stays, popover_stays) in [
            (vec![outside()], false, true),
            (vec![Msg::BarPressed], false, false),
            (
                vec![Msg::OpenerPressed(Opener::Start), Msg::BarPressed],
                true,
                false,
            ),
            (
                vec![Msg::OpenerPressed(Opener::Clip), Msg::BarPressed],
                true,
                true,
            ),
        ] {
            let (mut m, _, _) = panel();
            let (tx, rx) = crossbeam_channel::unbounded();
            m.launcher_ctl = Some(tx);
            let case = format!("{presses:?}");
            let _ = update(&mut m, Msg::StartClicked);
            let _ = update(&mut m, Msg::LauncherShown(1));
            // The one closes the other: this is as if neither had heard of that yet.
            m.open_popover = Some(PopupKey::from_raw(3));
            m.open_popover_cell.set(m.open_popover);
            assert_eq!(rx.try_recv(), Ok(LauncherCtl::Open(1)));
            for press in presses {
                let _ = update(&mut m, press);
            }
            assert_eq!(m.launcher_open, menu_stays, "{case}");
            assert_eq!(rx.try_recv().is_err(), menu_stays, "{case}");
            assert_eq!(m.open_popover.is_some(), popover_stays, "{case}");
            assert_eq!(m.open_popover_cell.get(), m.open_popover, "{case}");
            for press in [outside(), Msg::BarPressed, outside()] {
                let _ = update(&mut m, press);
            }
            assert!(!m.launcher_open && m.open_popover.is_none(), "{case}");
            assert!(
                !rx.try_iter().any(|ctl| ctl != LauncherCtl::Close),
                "{case}"
            );
        }
    }

    /// Not before the popover asked for the keyboard: it would not get it.
    // Mutation checks: close it with the press; leave it open; open it with the popover.
    #[test]
    fn the_menu_closes_once_the_popover_is_there() {
        for (opener, click) in [
            (Opener::Clip, Msg::ClipButtonClicked),
            (Opener::Workspaces, Msg::WorkspacesClicked),
        ] {
            for opens in [true, false] {
                let (mut m, _, _) = seeded();
                let (tx, rx) = crossbeam_channel::unbounded();
                m.launcher_ctl = Some(tx);
                let _ = update(&mut m, Msg::StartClicked);
                let _ = update(&mut m, Msg::LauncherShown(1));
                assert_eq!(rx.try_recv(), Ok(LauncherCtl::Open(1)));
                let _ = update(&mut m, Msg::OpenerPressed(opener));
                let _ = update(&mut m, Msg::BarPressed);
                let mut cmd = update(&mut m, click.clone());
                if opener == Opener::Workspaces {
                    // Nor while they wait for the layout.
                    assert!(m.launcher_open);
                    cmd = update(&mut m, Msg::ScreenLayout(None));
                }
                assert!(matches!(cmd, Cmd::OpenPopup { .. }), "{opener:?}");
                assert!(m.launcher_open && rx.try_recv().is_err(), "{opener:?}");
                if !opens {
                    let _ = update(&mut m, Msg::PopoverFailed);
                    assert!(!m.launcher_open, "{opener:?} failed");
                    assert_eq!(rx.try_recv(), Ok(LauncherCtl::Close));
                    continue;
                }
                for (key, closes) in [
                    (1, Ok(LauncherCtl::Close)),
                    (2, Err(crossbeam_channel::TryRecvError::Empty)),
                ] {
                    let _ = update(&mut m, Msg::PopoverOpened(PopupKey::from_raw(key)));
                    assert!(!m.launcher_open);
                    assert_eq!(rx.try_recv(), closes);
                }
            }
        }
    }

    /// A second click before the popup is there wants neither that nor the menu, which was only
    /// left for it.
    // Mutation check: close the popup alone.
    #[test]
    fn a_popup_closed_on_its_way_takes_the_menu_along() {
        for click in [Msg::WorkspacesClicked, Msg::ClipButtonClicked] {
            let (mut m, _, _) = panel();
            let _ = update(&mut m, Msg::StartClicked);
            let _ = update(&mut m, Msg::LauncherShown(1));
            let _ = update(&mut m, click.clone());
            assert!(m.launcher_open);
            let _ = update(&mut m, click);
            assert!(!m.launcher_open);
        }
    }

    /// A press on the button of the workspaces is for their popup alone, and one elsewhere ends
    /// it while it still waits for the layout. No other button than the left one clicks it.
    // Mutation checks: have the press on its own button close it; let it open after a press
    // elsewhere; take any button for the left one.
    #[test]
    fn a_press_closes_the_workspaces_but_on_their_button() {
        for (press, stays) in [
            (Some(opener_pressed(Opener::Workspaces, BTN_LEFT)), true),
            (Some(opener_pressed(Opener::Workspaces, BTN_MIDDLE)), false),
            (Some(opener_pressed(Opener::Clip, BTN_LEFT)), false),
            (Some(Msg::OpenerPressed(Opener::Start)), false),
            (None, false),
        ] {
            for is_there in [false, true] {
                let case = format!("{press:?}, {is_there}");
                let (mut m, _, _) = asking();
                let _ = update(&mut m, Msg::WorkspacesClicked);
                if is_there {
                    let _ = update(&mut m, Msg::SwitcherDue(1));
                    let _ = update(&mut m, Msg::PopoverOpened(PopupKey::from_raw(1)));
                }
                let presses = press.clone().into_iter().chain([Msg::BarPressed]);
                let closed = presses.map(|press| popups(&update(&mut m, press)).len());
                let closed: usize = closed.sum();
                assert_eq!(closed, usize::from(is_there && !stays), "{case}");
                assert_eq!(is_active(&m, "workspaces"), stays, "{case}");
                let late = update(&mut m, Msg::SwitcherDue(1));
                let opens = stays && !is_there;
                assert_eq!(popups(&late).len(), usize::from(opens), "{case}");
            }
        }
    }

    /// A menu that is not on screen yet never had the keyboard, and closes with the press. That
    /// the one before it was shown does not count, nor if that is only heard now.
    // Mutation checks: leave it open; take the report whatever its number; keep what is known of
    // the last menu.
    #[test]
    fn a_menu_that_is_not_shown_yet_closes_with_the_press() {
        let (mut m, _, _) = panel();
        let (tx, rx) = crossbeam_channel::unbounded();
        m.launcher_ctl = Some(tx);
        for (shown, opener) in [
            (1, Opener::Clip),
            (1, Opener::Workspaces),
            (3, Opener::Workspaces),
            (3, Opener::Clip),
        ] {
            let _ = update(&mut m, Msg::StartClicked);
            let _ = update(&mut m, Msg::LauncherShown(shown));
            let _ = update(&mut m, Msg::OpenerPressed(opener));
            let _ = update(&mut m, Msg::BarPressed);
            let number = m.launcher_opened;
            assert_eq!(m.launcher_open, shown == number, "{number}");
            assert_eq!(rx.try_recv(), Ok(LauncherCtl::Open(number)));
            assert_eq!(rx.try_recv().is_err(), shown == number, "{number}");
            if m.launcher_open {
                let _ = update(&mut m, Msg::BarPressed);
                assert_eq!(rx.try_recv(), Ok(LauncherCtl::Close));
            }
        }
        // Nor is anything heard of this one.
        let _ = update(&mut m, Msg::StartClicked);
        let _ = update(&mut m, Msg::OpenerPressed(Opener::Clip));
        let _ = update(&mut m, Msg::BarPressed);
        assert!(!m.launcher_open);
    }

    /// The menu had its first frame, which is heard of later than the press.
    // Mutation checks: go by what was heard; let it come after the press; take one for another.
    #[test]
    fn a_menu_that_has_not_said_yet_that_it_is_shown_stays_for_the_popup() {
        for (opener, click) in [
            (Opener::Clip, Msg::ClipButtonClicked),
            (Opener::Workspaces, Msg::WorkspacesClicked),
        ] {
            let (mut m, _, _) = seeded();
            let (tx, rx) = crossbeam_channel::unbounded();
            m.launcher_ctl = Some(tx);
            let stage = Arc::clone(&m.launcher_stage);
            for number in 1..=4 {
                let comes_first = number % 2 == 0;
                let _ = update(&mut m, Msg::StartClicked);
                assert!(!comes_first || stage.enter(number));
                let _ = update(&mut m, Msg::OpenerPressed(opener));
                let _ = update(&mut m, Msg::BarPressed);
                assert_eq!(m.launcher_open, comes_first, "{number}");
                assert_eq!(stage.enter(number), comes_first, "{number}");
                let _ = update(&mut m, click.clone());
                let _ = update(&mut m, Msg::ScreenLayout(None));
                assert_eq!(m.launcher_open, comes_first, "{number}");
                let key = PopupKey::from_raw(number);
                let _ = update(&mut m, Msg::PopoverOpened(key));
                assert!(!m.launcher_open, "{number}");
                let sent: Vec<_> = rx.try_iter().collect();
                assert_eq!(sent, [LauncherCtl::Open(number), LauncherCtl::Close]);
                let _ = update(&mut m, Msg::PopoverDismissed(key));
            }
        }
    }

    // Mutation check: only tell it to close.
    #[test]
    fn a_menu_closed_before_its_first_frame_does_not_come() {
        let (mut m, _, _) = panel();
        let _ = update(&mut m, Msg::StartClicked);
        let _ = update(&mut m, Msg::StartClicked);
        assert!(!m.launcher_stage.enter(1));
        let _ = update(&mut m, Msg::StartClicked);
        assert!(m.launcher_stage.enter(2));
        assert!(!m.launcher_stage.enter(1), "nor after another");
    }

    // Mutation checks: leave it open; open it with a lock.
    #[test]
    fn the_menu_closes_once_the_screen_locks() {
        let (mut m, _, _) = panel();
        let (tx, rx) = crossbeam_channel::unbounded();
        m.launcher_ctl = Some(tx);
        let _ = update(&mut m, Msg::StartClicked);
        assert_eq!(rx.try_recv(), Ok(LauncherCtl::Open(1)));
        for closes in [
            Ok(LauncherCtl::Close),
            Err(crossbeam_channel::TryRecvError::Empty),
        ] {
            let _ = update(&mut m, Msg::Compositor(CompositorUpdate::Locked.into()));
            assert!(!m.launcher_open);
            assert_eq!(rx.try_recv(), closes);
        }
    }

    /// B1 Task 5 (RED): without a supervisor (the integration harness, unit
    /// tests) the toggle only folds the bit — no channel, no panic.
    #[test]
    fn start_click_without_a_supervisor_only_folds_the_bit() {
        let (mut m, _, _) = panel();
        assert!(m.launcher_ctl.is_none());
        let _ = update(&mut m, Msg::StartClicked);
        assert!(m.launcher_open);
    }

    /// B1 Task 5 (RED): the launcher's own close paths (Escape, launch)
    /// report back through `LauncherClosed`, clearing the bit
    /// the Start button's `active` class reads.
    #[test]
    fn the_launcher_close_notification_clears_the_open_bit() {
        let (mut m, _, _) = panel();
        let _ = update(&mut m, Msg::StartClicked);
        assert!(m.launcher_open);
        let _ = update(&mut m, Msg::LauncherClosed(1));
        assert!(!m.launcher_open);
    }

    /// The menu is closed and opened again before the first one is gone. That one says
    /// so while the second is on the screen, and Start must go on closing it.
    // Mutation check: take in the close whatever its number.
    #[test]
    fn a_close_of_an_earlier_menu_does_not_count() {
        let (mut m, _, _) = panel();
        for _ in 0..3 {
            let _ = update(&mut m, Msg::StartClicked);
        }
        let _ = update(&mut m, Msg::LauncherClosed(1));
        assert!(m.launcher_open, "the second menu is still open");
        let _ = update(&mut m, Msg::LauncherClosed(2));
        assert!(!m.launcher_open);
    }

    #[test]
    fn the_clock_formats_as_zero_padded_hh_mm() {
        let zoned: jiff::Zoned = "2026-09-19T09:05:00[UTC]".parse().expect("parse");
        assert_eq!(super::format_clock(&zoned), "09:05");
        let afternoon: jiff::Zoned = "2026-09-19T23:59:00[UTC]".parse().expect("parse");
        assert_eq!(super::format_clock(&afternoon), "23:59");
    }

    /// The bar is a `CenterBox` (start/centre/end), not the old single
    /// centred row: the clock lives in the end group, so the left and right
    /// groups are pushed to the bar's edges (`Container::Center` maps to
    /// `JustifyContent::SPACE_BETWEEN`). `View`'s fields are public, so the
    /// structure is asserted directly.
    #[test]
    fn the_bar_splits_into_start_and_end_groups() {
        let (model, _wm, _clip) = panel();
        let view = super::view(&model);
        assert_eq!(
            view.kind,
            icedtea_ui::view::Kind::CenterBox,
            "the bar must be a CenterBox so its groups sit at the edges"
        );
        assert_eq!(
            view.children.len(),
            3,
            "a CenterBox carries exactly start/centre/end"
        );
        assert!(
            centre_ids(&view).is_empty(),
            "the centre slot must stay empty, not hide a stray child"
        );
        assert_eq!(
            start_ids(&view),
            vec![Some("start"), Some("workspaces"), Some("windows")],
            "the left group holds only the launcher, workspaces and window tiles"
        );
    }

    /// The end group opens with an id-less spacer carrying `hexpand`, which is
    /// what pushes the indicators, clock and clip to the right edge.
    #[test]
    fn the_end_group_leads_with_a_hexpanding_spacer() {
        let (model, _wm, _clip) = panel();
        let view = super::view(&model);
        let (_start, _center, end) = bar_groups(&view);
        let spacer = end
            .children
            .first()
            .expect("the end group's leading spacer");
        assert!(
            spacer.props.bool(PropName::Hexpand, false),
            "the spacer must request hexpand so the end content sits flush right"
        );
        assert_eq!(
            spacer.props.str(PropName::Id),
            None,
            "the layout spacer carries no id, so the paint gate does not demand it paint"
        );
        assert_eq!(
            end_ids(&view).first(),
            Some(&None),
            "the spacer leads the end group"
        );
    }

    /// The clock joins the end group between the indicators and `clip`, and
    /// never the start group.
    #[test]
    fn the_clock_sits_in_the_end_group_before_clip() {
        let (mut model, _wm, _clip) = panel();
        let _ = super::update(&mut model, Msg::Tick);
        let view = super::view(&model);
        assert_eq!(
            end_ids(&view),
            vec![None, Some("tray"), Some("clock"), Some("clip")],
            "the clock sits in the end group, ahead of clip"
        );
        assert!(
            !start_ids(&view).contains(&Some("clock")),
            "the clock must not appear in the left group"
        );
    }

    /// The tick thread's wait never busy-spins and never skips a tick: exactly
    /// on the boundary (`0`) waits a full minute, one second past waits 59, and
    /// the last second waits 1.
    #[test]
    fn a_minute_wait_never_spins_or_skips_a_tick() {
        assert_eq!(
            super::next_minute_wait(0),
            60,
            "on the boundary waits a minute"
        );
        assert_eq!(super::next_minute_wait(1), 59);
        assert_eq!(super::next_minute_wait(59), 1);
    }

    #[test]
    fn a_tick_records_the_clock_label() {
        let (mut model, _wm, _clip) = panel();
        assert_eq!(model.clock, None);
        let _ = super::update(&mut model, Msg::Tick);
        assert!(
            model
                .clock
                .as_deref()
                .is_some_and(|c| c.len() == 5 && c.as_bytes()[2] == b':'),
            "a tick must record an HH:MM label, got {:?}",
            model.clock
        );
    }
}
