//! The `org.icedtea.Compositor` D-Bus service.
//!
//! Per the binding threading-model ruling from task 7: this runs on its own
//! dedicated thread and talks to the compositor's own loop only by message
//! passing -- never touching `State` directly. Two channels cross that
//! boundary:
//!
//! - `events_rx` (compositor -> this thread): every `contract::Event`
//!   produced by a `State`/`WindowManager` mutation, forwarded here as a
//!   D-Bus signal by a dedicated emitter thread spawned from
//!   [`spawn_service`]. This is the consumer the task-7 handoff comment in
//!   `main.rs` promised for the previously-undrained `_dbus_rx` channel.
//! - `cmd_tx` (this thread -> compositor): [`DbCommand`]s produced by
//!   incoming [`CompositorInterface`] method calls, applied to `State` by whatever
//!   drains this channel (see `State::handle_command`).
//!
//! The command channel is a `crossbeam_channel::Sender`, drained by the
//! compositor's own event loop once per turn. It used to be paired with a
//! dedicated event-source abstraction that woke the loop on a send; with
//! that library gone the loop polls instead, which is the same latency in
//! practice because it wakes on every input and frame event anyway.
//!
//! ## Deviations from the task-12 brief
//!
//! (Standing human ruling: the plan's stated invariants/intended semantics
//! govern over its verbatim sample code; deviations are documented here.)
//!
//! - **Bus name ownership.** The brief's Step-3 sample connects to the
//!   session bus and registers the interface object but never calls
//!   `request_name`, so nothing would actually own `org.icedtea.Compositor` --
//!   the brief's own Step-5 manual verification
//!   (`gdbus --dest org.icedtea.Compositor ...`) would fail with "name has no
//!   owner" as written. Added below, after the interface is registered
//!   (so the object already exists by the time anyone can observe the name
//!   becoming owned).
//! - **`CompositorInterface::conn` field dropped.** The brief's sample struct
//!   carries a `conn: Connection` field that no `#[interface]` method ever
//!   reads (every method just forwards onto `cmd_tx`); an unread field is a
//!   `dead_code` warning under this workspace's `-D warnings` gate. Nothing
//!   in this task's interface needs a connection handle on `self` --
//!   `emit_signal` runs from the separate emitter thread against its own
//!   connection clone.
//! - **Signal payload typing.** The brief's sample builds one `payload`
//!   local via a `match` whose arms produce differently-shaped tuples
//!   (`(WindowInfo,)`, `(u32,)`, `(u32, WindowUpdate)`, ...) bound to a
//!   single variable -- that doesn't type-check (a `match` expression must
//!   produce one concrete type). `emit_signal` is called directly inside
//!   each arm below instead, each against its own concretely-typed body.
//! - **The emitter thread, and the return type that carries it.** It sleeps until there is an
//!   event to send, the bus drops the connection, or the compositor quits: nothing here is
//!   looked for every so often. Quitting is told by the end of `quit`, and `lib.rs` then waits
//!   for the thread, so that it is not severed mid-`emit_signal`, but no longer than
//!   [`wait_for_emitter`] does. That is why `spawn_service` returns
//!   `(Connection, JoinHandle<()>)`, not just the brief's bare `Connection`.

use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, select_biased};
use icedtea_bus::{Connection, block_on};
use icedtea_contract::{
    COMPOSITOR_BUS_NAME, COMPOSITOR_PATH, Event, Expiry, OpenOutcome, ScreenLayout, SeqEvent,
    Snapshot, WindowId,
};
use icedtea_registry::bus;
use zbus::OwnedVariant;
use zbus::interface;

/// Commands sent from the D-Bus interface thread to the compositor's main
/// loop. Applied to `State` by `State::handle_command`.
///
/// `#[non_exhaustive]` (review): this enum grows a variant every time the
/// test harness needs a new oracle, and every consumer lives either in this
/// crate (unaffected by the attribute) or in an integration-test crate that
/// only *constructs* variants (still allowed) -- so a new variant can never
/// be a silent-match bug downstream.
///
/// The `Test-only` variants are an internal harness channel, not wire API:
/// they are never exposed through `CompositorInterface` and remain subject
/// to additive change as tests need new oracles. Test-only variants churn,
/// so downstream exhaustive matches should include a wildcard arm.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub enum DbCommand {
    Focus(WindowId),
    Close(WindowId),
    Minimize(WindowId, bool),
    Maximize(WindowId, bool),
    Fullscreen(WindowId, bool),
    SetWorkspace(u32),
    MoveToWorkspace(WindowId, u32),
    ReloadConfig,
    /// Until when it holds, as the loop may have hung since, and who hears that the session
    /// ends. If it does not, the sender is dropped.
    Quit(Expiry, Sender<()>),
    GetState(Sender<Snapshot>),
    /// Which process the shell is, if there is one.
    ShellIs(Option<u32>),
    /// Where the screens are, and which window is above which.
    ScreenLayout {
        reply: Sender<ScreenLayout>,
    },
    /// `process` says that the start menu is open now, or closed, after the
    /// [`Event::StartMenuRequested`] or [`Event::StartMenuDismissed`] of this number, or that the
    /// notification area is after the [`Event::TrayRequested`] or the same dismissal.
    StartMenuIs {
        process: Option<u32>,
        event: u64,
        is_open: bool,
    },
    /// `process` says that the user has clicked the icon of the program that is `of`. The same goes
    /// for whom it is heard from.
    TrayActivated {
        process: Option<u32>,
        of: u32,
    },
    /// Launch one allowlisted app by `.desktop` id (the B1 launcher path).
    /// The compositor resolves `app_id` against its own index copy and
    /// execs the entry's `Exec` via `parse_spawn_argv` + a direct
    /// `Command::spawn` -- no argv ever crosses the bus (see
    /// `State::apply_action`'s doc for why a raw spawn passthrough would be
    /// a remote code-execution path). Replies `true` on a successful spawn,
    /// `false` for an unknown id, an unparseable `Exec`, or a spawn failure.
    /// Round-trip shape follows `GetState` above.
    SpawnApp {
        app_id: String,
        /// It is not launched later than this.
        until: Expiry,
        reply: Sender<bool>,
    },
    /// Open `addresses` with the program of this id, if it is not too late by then. What
    /// [`crate::open`] takes, and nothing else, becomes words of its command line.
    ///
    /// Whether the user was asked about a file that could be run cannot be known here: that is for
    /// whoever calls this.
    OpenWith {
        app_id: String,
        addresses: Vec<String>,
        until: Expiry,
        /// How many programs were started so far.
        started: Arc<AtomicU32>,
        /// How it ended.
        reply: Sender<OpenOutcome>,
    },
    /// Launch the settings app like [`DbCommand::SpawnApp`] does, on the page of this name, or on
    /// none in particular for an empty one. `false` for a name that no page has.
    OpenSettings {
        page: String,
        until: Expiry,
        reply: Sender<bool>,
    },
    /// Test-only: synthesize a touch-down at `(x, y)` for touch point `id`
    /// via `wlr::Runtime::inject_touch_down`, replying with the grab serial
    /// it mints (`None` if there is no seat or no surface under the point).
    /// Not reachable from `CompositorInterface` -- only the test harness sends
    /// this, directly onto `cmd_tx`, since injecting synthetic touch input
    /// makes no sense as a D-Bus-exposed production operation.
    InjectTouchDown {
        x: f64,
        y: f64,
        id: i32,
        time_msec: u32,
        reply: Sender<Option<u32>>,
    },
    /// Test-only: synthesize a touch-motion to `(x, y)` for touch point
    /// `id` via `wlr::Runtime::inject_touch_motion`. `reply` is purely a
    /// synchronization ack -- see `InjectTouchDown`'s doc -- so the harness
    /// call blocks until the injection has actually run on the compositor
    /// thread instead of racing ahead of it.
    InjectTouchMotion {
        x: f64,
        y: f64,
        id: i32,
        time_msec: u32,
        reply: Sender<()>,
    },
    /// Test-only: synthesize a touch-up for touch point `id` via
    /// `wlr::Runtime::inject_touch_up`. See `InjectTouchDown`'s doc.
    InjectTouchUp {
        id: i32,
        time_msec: u32,
        reply: Sender<()>,
    },
    /// Test-only: drive the M7 touch-cancel consumer path. Headless has no
    /// wire producer for cancels (they come from hardware), so this calls
    /// the real `SeatHandler::touch_cancelled` on the loop thread; the
    /// wire cancel to the client (the crate's token-consuming
    /// `send_cancel`) stays hardware-driven. See `InjectTouchDown`'s doc
    /// for why this is not a `CompositorInterface` operation.
    InjectTouchCancel {
        reply: Sender<()>,
    },
    /// Test-only: drive the M7 gesture consumer path. Headless has no
    /// gesture hardware, so this calls the real
    /// `SeatHandler::gesture_began`/`gesture_ended` on the loop thread with
    /// an id that names no live pointer (harmless by the handlers'
    /// contract). See `InjectTouchDown`'s doc.
    InjectGesture {
        began: bool,
        reply: Sender<()>,
    },
    /// Test-only: drive the M7 switch consumer path with a
    /// hardware-decoded `(type, on)` pair no headless device can produce.
    /// Calls the same `apply_switch_toggle` the live `switch_toggled`
    /// handler calls after resolving the pair from the runtime aggregate.
    /// See `InjectTouchDown`'s doc.
    InjectSwitchToggle {
        switch_type: wlr::SwitchType,
        on: bool,
        reply: Sender<()>,
    },
    /// Test-only: read the drag icon's current scene layout position via
    /// `wlr::Runtime::drag_icon_position`, replying with `None` if no drag
    /// with a visible icon is in progress. Not reachable from
    /// `CompositorInterface` -- only the test harness sends this, same reasoning
    /// as `InjectTouchDown`.
    DragIconPosition {
        reply: Sender<Option<(i32, i32)>>,
    },
    /// Test-only: read `State::popups_dismissed` -- how many popups this
    /// compositor has itself closed through `wlr::Runtime::dismiss_popup`
    /// since boot. Not reachable from `CompositorInterface` -- only the test
    /// harness sends this, same reasoning as `DragIconPosition`.
    ///
    /// The *count* rather than the order is what the harness needs, because
    /// the order is not observable from a client: wlroots frees a popup's
    /// children before the popup itself, so the `xdg_popup.popup_done` events
    /// reach the wire deepest-first however the caller iterated. What a
    /// shallow-first caller loses is rows -- it finds the deeper popups
    /// already swept and under-counts. See
    /// `compositor/tests/popups.rs`'s
    /// `destroying_a_parent_destroys_its_popup_chain_without_a_double_free`.
    PopupsDismissed {
        reply: Sender<usize>,
    },
    /// Whether the shortcuts are held back, also by the settings app, of which the snapshot does
    /// not tell. Only the harness sends this.
    HoldsShortcutsBack {
        reply: Sender<bool>,
    },
    /// Whether the session is locked, and the desktop off every screen.
    /// Backs both `CompositorInterface::is_locked` (the production `IsLocked()`
    /// D-Bus method).
    SessionLocked {
        reply: Sender<bool>,
    },
    /// Whether the session is locked, and what its lock screen is doing. Backs
    /// `CompositorInterface::lock_screen`.
    LockScreen {
        reply: Sender<(bool, icedtea_contract::LockScreenState)>,
    },
    /// How often the session was locked. See `CompositorInterface::lock_count`.
    LockCount {
        reply: Sender<u32>,
    },
    /// The compositor is about to lock the session itself, or is done with it.
    /// Sent by [`crate::sleep`] alone.
    OwnLock {
        expected: bool,
        reply: Sender<()>,
    },
    /// The machine is about to sleep and is not to have the desktop on its screens when it
    /// wakes, which takes this long at most, or that is over. Sent by [`crate::sleep`] alone.
    Sleeping(Option<Duration>),
    /// Whether the setting that names the locker is damaged, so that there is none.
    /// Sent by [`crate::sleep`] alone.
    LockerDamaged(bool),
    /// The name of the Wayland socket. Backs
    /// `CompositorInterface::wayland_display`.
    WaylandDisplay {
        reply: Sender<Option<String>>,
    },
    /// Test-only: read `wlr::Runtime::input_method_active` via `wayland`'s
    /// runtime handle. Not reachable from `CompositorInterface` -- only the
    /// test harness sends this, same reasoning as `SessionLocked`.
    InputMethodActive {
        reply: Sender<bool>,
    },
    /// Test-only: read `wlr::Runtime::cursor_position` via `wayland`'s
    /// runtime handle. Not reachable from `CompositorInterface` -- only the test
    /// harness sends this, same reasoning as `SessionLocked`.
    CursorPosition {
        reply: Sender<(f64, f64)>,
    },
    /// Test-only: the scene position of the currently-placed input-method
    /// candidate popup, as the compositor positioned it (`set_node_position`
    /// on the node `add_input_popup_in_band` returned). `None` when no popup is
    /// placed. Read from `State`'s own record of the placed node (the crate
    /// exposes no by-id popup-position accessor), then resolved through
    /// `wlr::Runtime::node_position`. Not reachable from `CompositorInterface`
    /// -- only the test harness sends this, same reasoning as `CursorPosition`.
    InputPopupPosition {
        reply: Sender<Option<(i32, i32)>>,
    },
    /// Test-only: the scene node of the currently-placed input-method
    /// candidate popup (the `NodeId` `add_input_popup_in_band` returned, as
    /// `State` recorded it). `None` when no popup is placed. Paired with
    /// `SceneNodePosition`: a test captures the node while placed, tears the
    /// popup down, and asserts the node itself is gone — the tripwire that the
    /// crate destroys the popup's scene node on popup destroy (if the destroy
    /// call were deleted, `InputPopupPosition` would still return to `None`
    /// via bookkeeping while the node leaked). Not reachable from
    /// `CompositorInterface` -- only the test harness sends this.
    InputPopupNode {
        reply: Sender<Option<wlr::NodeId>>,
    },
    /// Test-only: the scene position of an arbitrary node by id, resolved
    /// through `wlr::Runtime::node_position`. `None` for an unknown or stale
    /// (destroyed) id. The second half of the popup-teardown tripwire: after
    /// capturing `InputPopupNode` and destroying the IME, the node must read
    /// `None`. Not reachable from `CompositorInterface`.
    SceneNodePosition {
        node: wlr::NodeId,
        reply: Sender<Option<(i32, i32)>>,
    },
    /// Test-only: the scene position of the preedit overlay, or `None` when
    /// no composing text is shown. The position is the compositor's own
    /// placement record (the crate exposes no buffer-position accessor), so
    /// the visibility half — `Some` while composing, `None` after
    /// commit-string/deactivate/focus-away — is the load-bearing assertion;
    /// the coordinates pin the caret-anchored placement. Not reachable from
    /// `CompositorInterface` -- only the test harness sends this, same
    /// reasoning as `CursorPosition`.
    PreeditOverlay {
        reply: Sender<Option<(i32, i32)>>,
    },
    /// Test-only: read `wlr::Runtime::cursor_shape` -- the named shape
    /// currently in force as the crate itself records it, `None` rendered as
    /// `"Default"` -- as its `Debug` name. Not reachable from `CompositorInterface` --
    /// only the test harness sends this, same reasoning as `SessionLocked`.
    CursorShape {
        reply: Sender<String>,
    },
    /// Test-only: the primary output's real geometry, straight off
    /// `State::outputs`. `None` before any output exists.
    ///
    /// Review finding F11: tests that need the output's extent (to address a
    /// `zwlr_virtual_pointer_v1.motion_absolute` coordinate, or to pick a
    /// point on bare desktop) used to discover it by maximizing a window and
    /// reading its geometry back -- which is the snap-gap-inset *usable*
    /// rect, not the output, and so was systematically short by the gap on
    /// each edge. Not reachable from `CompositorInterface` -- only the test
    /// harness sends this, same reasoning as `CursorShape`.
    OutputSize {
        reply: Sender<Option<icedtea_contract::Rectangle>>,
    },
    /// Test-only: read the `DISPLAY` name (`:N`) Xwayland advertises, via
    /// `wlr::Runtime::xwayland_display_name`. `None` when no Xwayland was
    /// created (the `Xwayland` binary is absent), so the X11 end-to-end test
    /// can skip cleanly. Available as soon as the manager reserves its display
    /// socket -- before the lazy `Xwayland` start -- which is exactly what lets
    /// the test read `DISPLAY`, connect an X11 client, and *trigger* that lazy
    /// start. Not reachable from `CompositorInterface` -- only the test harness sends
    /// this, same reasoning as `SessionLocked`.
    XwaylandDisplay {
        reply: Sender<Option<String>>,
    },
    /// Test-only: report whether `xwayland_ready` has fired — i.e. the lazy
    /// `Xwayland` has actually started and the crate has wired its seat (arming
    /// the clipboard/primary/DND bridge). Distinct from `XwaylandDisplay`, which
    /// answers as soon as the display socket is *reserved* (before the lazy
    /// start): a selection/DND test connects using `XwaylandDisplay`, then waits
    /// on this for the bridge to be live. Replaces the old
    /// republish-`DISPLAY`-on-ready barrier, which relied on a `set_var` from
    /// inside `run_all` (review finding #5). Not reachable from `CompositorInterface` --
    /// only the test harness sends this, same reasoning as `SessionLocked`.
    XwaylandReady {
        reply: Sender<bool>,
    },
    /// Test-only: probe every mapped override-redirect (OR) X11 pop-up the
    /// compositor is tracking in its M3 side-table, reading each one's *real*
    /// scene state — node position, whether it is parented in the band above
    /// managed toplevels, and whether it holds the seat keyboard — via the
    /// `wlr::Runtime` xwayland scene accessors. Lets the OR end-to-end test
    /// assert placement/stacking/focus without the OR surface ever entering the
    /// `Window` model (which is the whole point of the OR path). Not reachable
    /// from `CompositorInterface` -- only the test harness sends this, same reasoning as
    /// `SessionLocked`.
    XwaylandOverrideRedirect {
        reply: Sender<Vec<OverrideRedirectProbe>>,
    },
    /// Test-only: record the primary output's scale. The reply is `true` only
    /// when an output actually existed to record it on — `spawn` returns at the
    /// boot handshake, *before* `run_all` creates the headless output, so a scale
    /// set too early would otherwise be silently dropped yet still acked
    /// "recorded" (review finding #11). The harness helper polls on this `bool`
    /// until the output exists, making the ordering deterministic instead of a
    /// flaky red.
    SetOutputScaleForTest {
        scale: f64,
        reply: Sender<bool>,
    },
    /// Test-only: move a software output cursor to `(x, y)` on the next
    /// frame -- the damage stimulus for the commit/damage round-trip test.
    /// Staged commit damage never emits `output_damaged` (only software
    /// cursors and backend-specific logic do), so a scene rect cannot serve
    /// as the stimulus; an output-cursor move can, exactly as the `wlr`
    /// crate's own `output_feedback.rs` harness proves. Replies with a
    /// [`DamageProbeReport`]. Not reachable from `CompositorInterface` --
    /// only the test harness sends this, same reasoning as `SessionLocked`.
    MoveOutputCursorForTest {
        x: f64,
        y: f64,
        reply: Sender<DamageProbeReport>,
    },
    /// Test-only: emit one `request_state` signal on the next frame's live
    /// `wlr::Output` -- the request-state round-trip test's stimulus.
    /// `send_request_state` needs a live output handle plus a staged
    /// transaction, and `frame` is the only place after boot that has one
    /// (same shape as `MoveOutputCursorForTest`), so the emission -- stage
    /// a scale + transform that differ from live, emit, drop uncommitted
    /// (see the frame arm for why they must differ) -- waits there
    /// rather than running in the `DbCommand` handler itself. Replies with
    /// a [`RequestStateProbeReport`]. Not reachable from
    /// `CompositorInterface` -- only the test harness sends this, same
    /// reasoning as `SessionLocked`.
    EmitRequestStateForTest {
        reply: Sender<RequestStateProbeReport>,
    },
}

/// What [`DbCommand::MoveOutputCursorForTest`] reports back: whether the
/// stimulus landed, and the loop-thread snapshot the test anchors its
/// "subsequent frame commits" assertions to.
///
/// The damage entry the test asserts is the authoritative ordering key;
/// `kicked`/`frames`/`commits` are diagnostic snapshots of reach and
/// progress at stimulus time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DamageProbeReport {
    /// The cursor moved (wlroots accepted the move).
    pub moved: bool,
    /// How many live outputs the frame kick reached.
    pub kicked: usize,
    /// `State::frames` at stimulus time -- the test asserts it advanced.
    pub frames: u64,
    /// `State::commit_log.len()` at stimulus time -- the test asserts it grew.
    pub commits: usize,
}

/// What [`DbCommand::EmitRequestStateForTest`] reports back: whether the
/// emission ran, and on which live output with which staged mask, so the
/// test can pin `State::last_request` to exactly this delivery.
///
/// `id` + `fields` are the authoritative routing key the test pins
/// `State::last_request` against; the remaining fields are diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestStateProbeReport {
    /// `send_request_state` accepted the staged transaction and emitted.
    pub emitted: bool,
    /// The live output the emission ran on.
    pub id: wlr::OutputId,
    /// The staged mask at emission -- the test asserts `last_request`
    /// recorded exactly this for `id`.
    pub fields: wlr::CommittedFields,
    /// Frame kick reach at arming, mirroring `DamageProbeReport`; 0 means
    /// no frame will arrive.
    pub kicked: usize,
}

/// One mapped override-redirect X11 pop-up, as the test-only
/// [`DbCommand::XwaylandOverrideRedirect`] probe reports it — read straight off
/// the live scene, not the compositor's own bookkeeping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverrideRedirectProbe {
    /// The pop-up scene node's position, in layout coordinates — the proof it
    /// landed at its client-requested absolute coordinates.
    pub position: (i32, i32),
    /// Whether the node is parented in `Band::Top`, i.e. the band **above**
    /// every managed toplevel (`Band::Toplevel`) — the proof it stacks over
    /// managed windows.
    pub above_toplevel: bool,
    /// Whether the seat keyboard is currently pointed at this pop-up — the
    /// proof a focus-taking menu is navigable.
    pub keyboard_focused: bool,
}

/// Map a `contract::Event` to its D-Bus signal name, so the emitter thread
/// can dispatch. Pure and unit-tested.
pub fn event_signal_name(event: &Event) -> &'static str {
    match event {
        Event::WindowOpened(_) => "WindowOpened",
        Event::WindowClosed(_) => "WindowClosed",
        Event::WindowUpdated { .. } => "WindowUpdated",
        Event::WorkspaceSet { .. } => "WorkspaceSet",
        Event::WorkspaceList(_) => "WorkspaceList",
        Event::AltTabState(_) => "AltTabState",
        Event::ConfigReloaded(_) => "ConfigReloaded",
        Event::GestureBegan => "GestureBegan",
        Event::GestureEnded => "GestureEnded",
        Event::SwitchToggled { .. } => "SwitchToggled",
        Event::SessionLockChanged(_) => "SessionLockChanged",
        Event::ShortcutsInhibited(_) => "ShortcutsInhibited",
        Event::PressedOutside => "PressedOutside",
        Event::StartMenuRequested => "StartMenuRequested",
        Event::TrayRequested => "TrayRequested",
        Event::StartMenuDismissed => "StartMenuDismissed",
        Event::ScreensChanged => "ScreensChanged",
        // `Event` is `#[non_exhaustive]` (a cross-crate match needs this arm).
        // A future variant must add an explicit arm here *and* in `emit_event`
        // below. Warn loudly if one is ever missed: `UnknownEvent` is a
        // sentinel that keeps this match total, and the tests'
        // `every_known_event_variant_maps_to_a_named_signal` walks
        // `ALL_EVENTS` so a variant left on this arm fails there rather than
        // being dropped silently.
        _ => {
            tracing::warn!("Event variant has no signal-name mapping");
            "UnknownEvent"
        }
    }
}

/// The registered `org.icedtea.Compositor` interface object. Every method just
/// forwards a [`DbCommand`] onto the compositor's main loop; none of them
/// mutate compositor state directly (see this module's doc for why).
pub struct CompositorInterface {
    cmd_tx: crossbeam_channel::Sender<DbCommand>,
    /// Write half of the loop's D-Bus command wake pipe
    /// (`backend::wake_source`). `send` nudges it after every command so a
    /// compositor blocked in `dispatch(-1)` (idle: no damage, no input)
    /// wakes to drain `cmd_tx`'s receiver instead of waiting for whatever
    /// unrelated event happens along next.
    wake: UnixStream,
    /// How long `IsLocked` waits for the loop's `SessionLocked` answer before
    /// reading it as `false`. A field rather than the
    /// [`SESSION_LOCK_REPLY_BUDGET`] constant directly so a test can inject a
    /// millisecond budget and pin the production `is_locked` call site
    /// (review finding: the timeout test used to pin `is_locked_within`, which
    /// a regression reverting `is_locked` to an unbounded `recv()` would not
    /// have caught). Production always builds this from the constant.
    reply_budget: Duration,
    /// See [`Self::locker_display`].
    locker_socket: Arc<std::sync::Mutex<Option<crate::lock::ContextSocket>>>,
}

/// How long a launch may take. The menu waits a little longer for the answer.
const LAUNCH_LASTS: Duration = Duration::from_secs(4);

impl CompositorInterface {
    fn send(&self, cmd: DbCommand) {
        let _ = self.cmd_tx.send(cmd);
        crate::backend::wake(&self.wake);
    }

    /// Have the loop answer a command, within the budget.
    fn ask<T>(&self, command: impl FnOnce(Sender<T>) -> DbCommand) -> zbus::fdo::Result<T> {
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        self.send(command(reply_tx));
        reply_rx
            .recv_timeout(self.reply_budget)
            .map_err(|_| zbus::fdo::Error::Failed("the compositor does not answer".into()))
    }

    /// Ask for files to be opened. What this returns waits for the answer.
    fn open_until(
        &self,
        app_id: String,
        addresses: Vec<String>,
        until: Expiry,
    ) -> impl FnOnce() -> (u8, u32) + Send + 'static {
        let started = Arc::new(AtomicU32::new(0));
        let (reply, answer) = crossbeam_channel::bounded(1);
        self.send(DbCommand::OpenWith {
            app_id,
            addresses,
            until,
            started: Arc::clone(&started),
            reply,
        });
        move || {
            // One may be starting at the last moment. After that none is, or it is ended again.
            let left = until.left().unwrap_or_default() + Duration::from_secs(1);
            let outcome = answer.recv_timeout(left).unwrap_or(OpenOutcome::Late);
            (outcome as u8, started.load(Ordering::Relaxed))
        }
    }

    /// Ask for a program to be launched. What this returns waits for whether it was.
    fn launch_until(
        &self,
        command: impl FnOnce(Expiry, Sender<bool>) -> DbCommand,
    ) -> impl FnOnce() -> bool + Send + 'static {
        let (reply, answer) = crossbeam_channel::bounded(1);
        self.send(command(Expiry::after(LAUNCH_LASTS), reply));
        // As above.
        move || {
            let left = LAUNCH_LASTS + Duration::from_secs(1);
            answer.recv_timeout(left).unwrap_or(false)
        }
    }

    /// Have the loop end the session, if it gets to that in time.
    fn quit_until(&self, until: Expiry) -> zbus::fdo::Result<()> {
        let (reply, ends) = crossbeam_channel::bounded(1);
        self.send(DbCommand::Quit(until, reply));
        // The loop may just have taken it at the last moment.
        let left = until.left().unwrap_or_default() + Duration::from_secs(1);
        ends.recv_timeout(left)
            .map_err(|_| zbus::fdo::Error::TimedOut("the compositor did not get to it".into()))
    }

    /// The path of the socket for lockers, which is opened if it is not there.
    fn open_locker_socket(&self) -> zbus::fdo::Result<String> {
        let failed = |why: String| zbus::fdo::Error::Failed(why);
        let name = self
            .ask(|reply| DbCommand::WaylandDisplay { reply })?
            .ok_or_else(|| failed("no Wayland socket".into()))?;
        let mut opened = self
            .locker_socket
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if opened
            .as_ref()
            .is_some_and(|socket| !socket.path().exists())
        {
            // Before there is another, whose file it would remove.
            *opened = None;
        }
        let socket = match opened.take() {
            Some(socket) => socket,
            None => {
                let dir = std::env::var_os("XDG_RUNTIME_DIR")
                    .ok_or_else(|| failed("no runtime directory".into()))?;
                let common = std::path::Path::new(&dir).join(name);
                crate::lock::open_locker_socket(&common).map_err(|err| failed(err.to_string()))?
            }
        };
        let path = opened.insert(socket).path();
        path.to_str()
            .map(str::to_string)
            .ok_or_else(|| failed("a path that is no text".into()))
    }

    /// The `SessionLocked` round-trip body used by the `IsLocked` wire
    /// method: forward the command, then wait at most `budget` for the loop's
    /// answer, treating a timeout or a dropped reply as `false`. The production
    /// caller passes [`CompositorInterface::reply_budget`] (a field so a test
    /// can shorten it); a test that calls `is_locked` with a millisecond
    /// budget pins the call site, not just this helper.
    fn is_locked_within(&self, budget: Duration) -> bool {
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        self.send(DbCommand::SessionLocked { reply: reply_tx });
        reply_rx.recv_timeout(budget).unwrap_or(false)
    }
}

/// Reply budget for `IsLocked`'s synchronous `SessionLocked` round-trip,
/// matching `spawn_app`'s. Unbounded `recv` here was a DoS (review finding):
/// a wedged-but-alive loop would park the zbus dispatch thread forever, and
/// the session daemon polls `IsLocked` every 100ms while waiting for a lock.
const SESSION_LOCK_REPLY_BUDGET: Duration = Duration::from_secs(5);

/// Pure same-UID gate for the D-Bus sender-credential check below: a caller
/// may drive `spawn_app`/`quit` only when its UID equals the compositor's
/// own. Extracted as a pure function so the policy itself (`==`, nothing
/// subtler) is unit-testable without a bus; the D-Bus plumbing around it is
/// covered by the live tests.
pub fn sender_uid_allowed(caller_uid: u32, compositor_uid: u32) -> bool {
    caller_uid == compositor_uid
}

/// This process's own effective UID, parsed from `/proc/self/status`'s
/// `Uid:` line (real, effective, saved, fs: the second field). Dependency-
/// free (`rustix` here lacks the `process` feature and there is no `libc`
/// dependency to call `getuid` through; `UnixStream::peer_cred` would be
/// the same `SO_PEERCRED` source but is still unstable). The effective UID
/// is exactly what the bus daemon observes via `SO_PEERCRED` and reports
/// as `UnixUserID`, so the two sides of [`sender_uid_allowed`] are
/// comparable.
fn current_uid() -> Option<u32> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|rest| rest.split_whitespace().nth(1))
        .and_then(|uid| uid.parse().ok())
}

/// One of the numbers that the bus knows of a sender, by its name in the answer
/// of `org.freedesktop.DBus.GetConnectionCredentials`: `UnixUserID` or
/// `ProcessID`. `None` on any failure (no bus, unknown sender, no such number)
/// -- callers treat unresolvable as denied (fail-closed).
///
/// Not over the connection that the call came in on: to ask there, from inside
/// its own method handler, risks stalling that connection's executor. The one
/// that is used is shared ([`bus::connect_shared`]), and only ever blocks this
/// handler thread. These calls (`spawn_app`, `quit`, `start_menu_is`) are rare
/// enough that a round trip each is negligible.
fn caller_credential(sender: &str, name: &str) -> Option<u32> {
    let reply =
        bus::connect_shared(zbus::connection::Builder::session(), bus::PATIENCE).and_then(|conn| {
            conn.call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "GetConnectionCredentials",
                &(sender,),
            )
        });
    let reply = reply
        .inspect_err(|err| {
            let is_timeout = bus::is_timeout(err);
            tracing::error!(%err, is_timeout, sender, "the bus does not say who calls");
        })
        .ok()?;
    let creds: HashMap<String, OwnedVariant> = reply.body().deserialize().ok()?;
    creds.get(name).and_then(|v| u32::try_from(v).ok())
}

/// Fail-closed gate shared by `spawn_app` and `quit`: allow only callers
/// whose UID matches this process's own, so a bus-forwarded caller or any
/// other user on the machine cannot launch programs or quit the compositor
/// through this interface. `header` is a `#[zbus(header)]` injection -- not
/// a wire argument, so the introspection XML (and the shell-side pin tests)
/// is unchanged.
fn caller_is_self(header: &zbus::message::Header<'_>) -> bool {
    let (Some(sender), Some(own)) = (header.sender(), current_uid()) else {
        tracing::warn!("denying D-Bus call with no sender or no own UID");
        return false;
    };
    let sender = sender.as_str();
    let allowed =
        caller_credential(sender, "UnixUserID").is_some_and(|uid| sender_uid_allowed(uid, own));
    if !allowed {
        tracing::warn!(sender, "denying D-Bus call from foreign-UID sender");
    }
    allowed
}

#[interface(name = "org.icedtea.Compositor")]
impl CompositorInterface {
    fn focus_window(&self, id: u32) {
        self.send(DbCommand::Focus(WindowId(id)));
    }
    fn close_window(&self, id: u32) {
        self.send(DbCommand::Close(WindowId(id)));
    }
    fn minimize_window(&self, id: u32, toggle: bool) {
        self.send(DbCommand::Minimize(WindowId(id), toggle));
    }
    fn maximize_window(&self, id: u32, toggle: bool) {
        self.send(DbCommand::Maximize(WindowId(id), toggle));
    }
    fn fullscreen_window(&self, id: u32, toggle: bool) {
        self.send(DbCommand::Fullscreen(WindowId(id), toggle));
    }
    fn set_workspace(&self, id: u32) {
        self.send(DbCommand::SetWorkspace(id));
    }
    fn move_window_to_workspace(&self, id: u32, workspace: u32) {
        self.send(DbCommand::MoveToWorkspace(WindowId(id), workspace));
    }
    fn get_state(&self) -> Snapshot {
        // Synchronous round-trip: ask the compositor for a snapshot. The
        // main loop answers this the moment it drains the `GetState`
        // command (see `State::handle_command`), so this blocks the
        // zbus dispatch for this connection only as long as one loop
        // iteration takes -- by design, per the brief.
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        self.send(DbCommand::GetState(reply_tx));
        reply_rx.recv().unwrap_or_else(|_| Snapshot {
            seq: 0,
            windows: vec![],
            workspaces: vec![],
            active_workspace: 0,
            ime_active: false,
            keyboard_layout: None,
            shortcuts_inhibited: false,
            cursor_visible: false,
            cursor_pos: None,
            touch_active: false,
        })
    }
    /// What a preview of the workspaces needs besides the state. It is asked for as one is
    /// opened, and nothing tells of it otherwise.
    fn screen_layout(&self) -> zbus::fdo::Result<ScreenLayout> {
        self.ask(|reply| DbCommand::ScreenLayout { reply })
    }
    /// The wire-contract revision this compositor speaks
    /// ([`icedtea_contract::COMPOSITOR_CONTRACT_VERSION`]), so a client can
    /// name a mismatch instead of only discovering one as a
    /// `SignatureMismatch` on its first typed call (review finding F7).
    ///
    /// A read-only zbus *property*: adding it leaves every method signature
    /// on this interface exactly as it was, so it cannot itself be the
    /// incompatibility it exists to report.
    #[zbus(property)]
    fn version(&self) -> u32 {
        icedtea_contract::COMPOSITOR_CONTRACT_VERSION
    }
    fn reload_config(&self) {
        self.send(DbCommand::ReloadConfig);
    }
    /// Whether the session is currently locked (A3). Synchronous round-trip
    /// like `get_state`: the main loop answers the moment it drains the
    /// `SessionLocked` command (see `State::handle_command`), so this blocks
    /// the zbus dispatch for this connection only as long as one loop
    /// iteration takes. A dropped reply (loop gone) reads as `false`; a loop
    /// that stays wedged past the 5s budget also reads as `false`
    /// (timeout-means-false, never a panic, never a hang) -- see
    /// [`SESSION_LOCK_REPLY_BUDGET`]. This is the production promotion of the
    /// previously test-only `SessionLocked` read; the `icedtea-session`
    /// daemon polls it both before spawning a locker and while waiting for a
    /// lock to confirm.
    ///
    /// **Threat model (review finding).** Decision: keep this ungated.
    /// Lock state is deliberately world-readable to any peer on the same-user
    /// session bus; this method reveals only a boolean, and `SessionLockChanged`
    /// is already a broadcast signal (`dest: None`), so gating only the method
    /// would be inconsistent (and would not hide the signal oracle). The polling
    /// session daemon also calls this every 100ms, so a per-call `caller_uid`
    /// resolution (a round trip to the bus each time, see [`caller_credential`]) would
    /// add a round-trip to every poll. Lock state is a presence/timing oracle
    /// only to peers already in the user's session; treat the session bus as
    /// same-user-trust and do not put anything more sensitive on this interface.
    fn is_locked(&self) -> bool {
        self.is_locked_within(self.reply_budget)
    }
    /// Whether the session is locked, and whether a lock screen is there to
    /// unlock it, or no output to have one on. One that is locked without is waiting for the session daemon
    /// to start one. Unlike `is_locked`, no answer from the loop is an error:
    /// who starts lock screens must not take it for unlocked. Open to the
    /// session for the same reasons.
    fn lock_screen(&self) -> zbus::fdo::Result<(bool, u8)> {
        let (locked, state) = self.ask(|reply| DbCommand::LockScreen { reply })?;
        Ok((locked, state as u8))
    }
    /// How often the session was locked since the compositor started. Whoever starts
    /// a locker can tell by it, once that has ended and the session is not locked,
    /// whether it was meanwhile. Open to the session for the same reasons.
    fn lock_count(&self) -> zbus::fdo::Result<u32> {
        self.ask(|reply| DbCommand::LockCount { reply })
    }
    /// The Wayland socket to connect to. A client that outlives a crash of the
    /// compositor may find the next one at another name.
    fn wayland_display(&self) -> zbus::fdo::Result<String> {
        self.ask(|reply| DbCommand::WaylandDisplay { reply })?
            .ok_or_else(|| zbus::fdo::Error::Failed("no Wayland socket".into()))
    }
    /// The Wayland socket for the lockers of the session daemon, by its path. A lock
    /// that is held already is only given to who comes through this one, so it is
    /// not for everyone, though every program of the user's can ask. See "Who may
    /// lock" in `docs/superpowers/specs/2026-09-19-de-session-vm-design.md`.
    fn locker_display(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<String> {
        if !caller_is_self(&header) {
            return Err(zbus::fdo::Error::AccessDenied("not the same user".into()));
        }
        self.open_locker_socket()
    }
    /// End the session. `TimedOut` is that it was asked for too long ago, or that the loop did
    /// not get to it until then, and does not do it later either.
    fn quit(
        &self,
        until: Expiry,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        if !caller_is_self(&header) {
            return Err(zbus::fdo::Error::AccessDenied("not the same user".into()));
        }
        self.quit_until(until)
    }
    /// Launch one allowlisted app by id, on a thread of the loop's (see `crate::launch`). `false`
    /// if that takes too long: the program is not there then, or not for long.
    async fn spawn_app(
        &self,
        app_id: String,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> bool {
        if !caller_is_self(&header) {
            return false;
        }
        let answer = self.launch_until(|until, reply| DbCommand::SpawnApp {
            app_id,
            until,
            reply,
        });
        icedtea_bus::aside(answer).await.unwrap_or(false)
    }
    /// Open files with the program of this id: an [`OpenOutcome`], and how many programs were
    /// started. One that the loop does not get to in time is not carried out later.
    async fn open_with(
        &self,
        app_id: String,
        addresses: Vec<String>,
        until: Expiry,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<(u8, u32)> {
        if !caller_is_self(&header) {
            return Err(zbus::fdo::Error::AccessDenied("not the same user".into()));
        }
        let answer = self.open_until(app_id, addresses, until);
        let no_thread = || zbus::fdo::Error::LimitsExceeded("no thread to wait for it".into());
        icedtea_bus::aside(answer).await.ok_or_else(no_thread)
    }
    /// Launch the settings app on one of its pages, see [`Self::spawn_app`]. A window of it that
    /// is there already goes to that page and comes to the front.
    async fn open_settings(
        &self,
        page: String,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> bool {
        if !caller_is_self(&header) {
            return false;
        }
        let answer =
            self.launch_until(|until, reply| DbCommand::OpenSettings { page, until, reply });
        icedtea_bus::aside(answer).await.unwrap_or(false)
    }
    /// The shell has done what the `StartMenuRequested`, `TrayRequested` or `StartMenuDismissed` of
    /// this number asked for: that is on screen now, or it is closed. Whatever was typed since goes
    /// there, or to the window. It counts from the process with the shell's name only.
    fn start_menu_is(
        &self,
        event: u64,
        is_open: bool,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) {
        let sender = header.sender();
        self.send(DbCommand::StartMenuIs {
            process: sender.and_then(|it| caller_credential(it.as_str(), "ProcessID")),
            event,
            is_open,
        });
    }

    /// The user has clicked the icon of the program with this process number: see
    /// `State::tray_activated`. It counts from the process with the shell's name only.
    fn tray_activated(&self, of: u32, #[zbus(header)] header: zbus::message::Header<'_>) {
        let sender = header.sender();
        self.send(DbCommand::TrayActivated {
            process: sender.and_then(|it| caller_credential(it.as_str(), "ProcessID")),
            of,
        });
    }
}

/// Serialize one `contract::Event` into its D-Bus signal on `conn`. Extracted
/// from the emitter thread so the production arms can be driven over a real
/// session bus by the wire test below (review finding: the `SessionLockChanged`
/// signal was previously only name-mapped in a unit test, never emitted on a
/// bus). Returns the `emit_signal` result so the caller can log; a broadcast
/// signal with no subscriber is not an error.
///
/// Review finding I2: `seq` is the first argument of every signal, so a
/// subscriber can drop signals already folded into the `GetState()` snapshot
/// it started from (`seq <= snapshot.seq`) and detect a gap (`seq >
/// last_seen + 1`) that means it must re-sync. Recorded signatures (kept in
/// step with `contract`'s own `wire_signatures_are_locked` test -- the
/// `attention` bit added the fifth `b` to `WindowInfo` and a SIXTH `ab` to
/// `WindowUpdate` -- whose bools run
/// maximized/minimized/fullscreen/focused/mapped/attention -- which is what
/// `COMPOSITOR_CONTRACT_VERSION` 2 names. Version 3 appended
/// `Snapshot.ime_active` to `GetState`'s reply; version 4 appends
/// `Snapshot.keyboard_layout` / `Snapshot.shortcuts_inhibited` (signature
/// `...ubasb`), which no signal below carries):
///   WindowOpened   t(ussuu(iiii)bbbbb)
///   WindowClosed   tu
///   WindowUpdated  tu(asa(iiii)auabababababab)
///   WorkspaceSet   tub
///   WorkspaceList  ta(us)
///   AltTabState    t(baut)
///   ConfigReloaded t(siii(sss)as)
///   GestureBegan   t
///   GestureEnded   t
///   SwitchToggled  (tb)
///   SessionLockChanged (tb)
///   ShortcutsInhibited (tb)
///   PressedOutside t
///   StartMenuRequested t
///   TrayRequested  t
///   StartMenuDismissed t
///   ScreensChanged t
/// (M7: the gesture signals carry no payload beyond `seq` -- the phase is the
/// member name itself, since the full-fidelity gesture data already reached
/// clients through the crate's token path and never belonged on this feed. A
/// bare `seq` rather than a 1-tuple keeps the body an ordinary `u64`.)
fn emit_event(conn: &Connection, seq: u64, event: &Event) -> zbus::Result<()> {
    let name = event_signal_name(event);
    let dest: Option<&str> = None;
    let result = match event {
        Event::WindowOpened(info) => conn.emit_signal(
            dest,
            COMPOSITOR_PATH,
            COMPOSITOR_BUS_NAME,
            name,
            &(seq, info.clone()),
        ),
        Event::WindowClosed(id) => conn.emit_signal(
            dest,
            COMPOSITOR_PATH,
            COMPOSITOR_BUS_NAME,
            name,
            &(seq, id.0),
        ),
        Event::WindowUpdated { id, update } => conn.emit_signal(
            dest,
            COMPOSITOR_PATH,
            COMPOSITOR_BUS_NAME,
            name,
            &(seq, id.0, update.clone()),
        ),
        Event::WorkspaceSet { id, active } => conn.emit_signal(
            dest,
            COMPOSITOR_PATH,
            COMPOSITOR_BUS_NAME,
            name,
            &(seq, *id, *active),
        ),
        Event::WorkspaceList(ws) => conn.emit_signal(
            dest,
            COMPOSITOR_PATH,
            COMPOSITOR_BUS_NAME,
            name,
            &(seq, ws.clone()),
        ),
        Event::AltTabState(s) => conn.emit_signal(
            dest,
            COMPOSITOR_PATH,
            COMPOSITOR_BUS_NAME,
            name,
            &(seq, s.clone()),
        ),
        Event::ConfigReloaded(a) => conn.emit_signal(
            dest,
            COMPOSITOR_PATH,
            COMPOSITOR_BUS_NAME,
            name,
            &(seq, a.clone()),
        ),
        Event::GestureBegan => {
            conn.emit_signal(dest, COMPOSITOR_PATH, COMPOSITOR_BUS_NAME, name, &seq)
        }
        Event::GestureEnded
        | Event::PressedOutside
        | Event::StartMenuRequested
        | Event::TrayRequested
        | Event::StartMenuDismissed
        | Event::ScreensChanged => {
            conn.emit_signal(dest, COMPOSITOR_PATH, COMPOSITOR_BUS_NAME, name, &seq)
        }
        Event::SwitchToggled { lid_closed } => conn.emit_signal(
            dest,
            COMPOSITOR_PATH,
            COMPOSITOR_BUS_NAME,
            name,
            &(seq, *lid_closed),
        ),
        Event::SessionLockChanged(is) | Event::ShortcutsInhibited(is) => conn.emit_signal(
            dest,
            COMPOSITOR_PATH,
            COMPOSITOR_BUS_NAME,
            name,
            &(seq, *is),
        ),
        // `Event` is `#[non_exhaustive]` (a cross-crate match needs this
        // arm). A future variant must add an explicit arm above; dropping it
        // loudly beats emitting a signal no subscriber's match rule names.
        _ => {
            tracing::warn!(signal = name, "unhandled Event variant; no signal emitted");
            Ok(())
        }
    };
    if let Err(err) = &result {
        tracing::warn!(signal = name, error = %err, "failed to emit D-Bus signal");
    }
    result
}

/// Give the emitter thread the time to end what it is sending as we quit. It may be opening the
/// bus again, or wait for one that hangs: then it ends with the process.
pub(crate) fn wait_for_emitter(emitter: &std::thread::JoinHandle<()>) {
    let quitting = Instant::now();
    while !emitter.is_finished() && quitting.elapsed() < Duration::from_secs(1) {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Spawn the D-Bus service: connects to the session bus, registers
/// [`CompositorInterface`] at [`COMPOSITOR_PATH`], claims [`COMPOSITOR_BUS_NAME`], and starts a
/// dedicated emitter thread that turns every `contract::Event` received on
/// `events_rx` into a D-Bus signal. If the bus drops the connection, that thread opens
/// another one: to end for it, as the other daemons do, would take every window along.
/// Returns the first connection (kept
/// alive by the caller for as long as the service should stay registered)
/// and the emitter thread's `JoinHandle`, so the caller can wait for it to
/// end once the sender of `quit` is dropped (see this module's doc for why a
/// bare `Connection` return, as the brief's "Produces" line has it, isn't
/// enough for that).
///
/// `cmd_wake` is the write half of a `backend::wake_source` registered by
/// the caller against the same `Runtime` the loop runs on -- see
/// `CompositorInterface::send`'s doc for why a command needs one at all.
pub fn spawn_service(
    events_rx: Receiver<SeqEvent>,
    cmd_tx: crossbeam_channel::Sender<DbCommand>,
    quit: Receiver<()>,
    cmd_wake: UnixStream,
) -> (Connection, std::thread::JoinHandle<()>) {
    match cmd_wake.try_clone() {
        Ok(wake) => crate::start_menu::follow_shell(crate::sleep::Loop::new(cmd_tx.clone(), wake)),
        Err(err) => tracing::warn!(%err, "no key is kept for the start menu"),
    }
    let locker_socket = Arc::default();
    let serve = move || -> zbus::Result<Connection> {
        let iface = CompositorInterface {
            cmd_tx: cmd_tx.clone(),
            wake: cmd_wake.try_clone()?,
            reply_budget: SESSION_LOCK_REPLY_BUDGET,
            locker_socket: Arc::clone(&locker_socket),
        };
        // `serve_at`, not `object_server().at()`: calls that came right after the name
        // was claimed could get lost with that, and their callers wait for ever.
        let builder = zbus::connection::Builder::session().serve_at(COMPOSITOR_PATH, iface);
        bus::connect(builder, bus::PATIENCE)
    };
    let conn = serve().expect("session bus available");
    conn.request_name(COMPOSITOR_BUS_NAME).unwrap_or_else(|err| {
        panic!(
            "failed to acquire the {COMPOSITOR_BUS_NAME} bus name -- is another icedtea-compositor \
             instance (or a stale connection holding the name) already running? ({err})"
        )
    });

    let mut emitter_conn = conn.clone();
    let emitter = std::thread::Builder::new().name("icedtea-emitter".to_string());
    let handle = emitter.spawn(move || {
        let mut lost = end_of(&emitter_conn);
        let mut retry = crossbeam_channel::never();
        let mut is_lost = false;
        loop {
            // In this order: whoever follows us takes a new connection for another compositor,
            // and asks for the state. What is sent before that nobody hears.
            select_biased! {
                recv(quit) -> _ => break,
                recv(lost) -> _ => {
                    lost = crossbeam_channel::never();
                    retry = crossbeam_channel::after(Duration::ZERO);
                }
                recv(retry) -> _ => {
                    let served = serve().and_then(|conn| {
                        conn.request_name(COMPOSITOR_BUS_NAME)?;
                        Ok(conn)
                    });
                    match served {
                        Ok(conn) => {
                            tracing::warn!("the bus had dropped us; serving again");
                            lost = end_of(&conn);
                            retry = crossbeam_channel::never();
                            emitter_conn = conn;
                            is_lost = false;
                        }
                        Err(err) => {
                            if !std::mem::replace(&mut is_lost, true) {
                                tracing::warn!(%err, "lost the bus, and cannot serve on it again yet");
                            }
                            retry = crossbeam_channel::after(bus::RECONNECT);
                        }
                    }
                }
                recv(events_rx) -> event => {
                    let Ok(SeqEvent { seq, event }) = event else {
                        break;
                    };
                    let _ = emit_event(&emitter_conn, seq, &event);
                }
            }
        }
    });
    let handle = handle.expect("failed to spawn a thread");

    (conn, handle)
}

/// What ends when `conn` does. The thread that waits for that keeps `conn` until then.
fn end_of(conn: &Connection) -> Receiver<()> {
    let conn = conn.clone();
    let (open, ended) = crossbeam_channel::bounded(0);
    std::thread::spawn(move || {
        conn.closed();
        drop(open);
    });
    ended
}

/// Open the socket for lockers without being asked, as soon as the loop runs: a
/// locker that keeps trying since before a crash finds it again by itself.
pub(crate) fn open_locker_socket(conn: &Connection) {
    let conn = conn.clone();
    std::thread::spawn(move || {
        let opened = conn
            .interface::<_, CompositorInterface>(COMPOSITOR_PATH)
            .map_err(zbus::fdo::Error::from)
            .and_then(|iface| block_on(iface.get()).open_locker_socket());
        if let Err(err) = opened {
            tracing::warn!(%err, "no socket for lockers until one is asked for");
        }
    });
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Quitting waits for the emitter, but not for a bus.
    // Mutation checks: join it; do not wait.
    #[test]
    fn quitting_waits_for_the_emitter_but_not_for_a_bus() {
        let start = Instant::now();
        wait_for_emitter(&std::thread::spawn(|| {
            std::thread::sleep(Duration::from_secs(20));
        }));
        assert!(start.elapsed() < Duration::from_secs(10));
        let emitter = std::thread::spawn(|| std::thread::sleep(Duration::from_millis(200)));
        wait_for_emitter(&emitter);
        assert!(emitter.is_finished());
    }
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};

    use icedtea_contract::{
        AltTabState, Appearance, COMPOSITOR_IFACE, Palette, Rectangle, WindowInfo, WindowUpdate,
        WorkspaceInfo,
    };
    use zbus::object_server::Interface as _;

    /// A private `dbus-daemon` this test owns, killed on drop. Mirrors the
    /// `settings`/`session` crates' hermetic-bus posture (grep
    /// `session/tests/cli.rs`): the developer's live session bus is never
    /// touched, and two parallel runs cannot see each other's signals.
    pub(crate) struct PrivateBus {
        pub(crate) address: String,
        child: Child,
    }

    impl PrivateBus {
        /// Spawn `dbus-daemon --session --nofork --print-address`; `None` if
        /// the binary is missing or never prints an address.
        pub(crate) fn spawn() -> Option<PrivateBus> {
            let mut child = Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .ok()?;
            let stdout = child.stdout.take()?;
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            if reader.read_line(&mut line).ok()? == 0 {
                let _ = child.kill();
                return None;
            }
            let address = line.trim().to_string();
            if address.is_empty() {
                let _ = child.kill();
                return None;
            }
            Some(PrivateBus { address, child })
        }
    }

    impl Drop for PrivateBus {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// Every currently-known `contract::Event` variant, one per arm of
    /// `event_signal_name` / `emit_event`. `Event` is `#[non_exhaustive]`, so
    /// the compositor's cross-crate match needs a wildcard; this list is what
    /// keeps that wildcard from silently swallowing a new variant. Adding a
    /// variant without wiring it here *and* in both matches fails
    /// `every_known_event_variant_maps_to_a_named_signal` and the live-bus
    /// emitter walk.
    const ALL_EVENTS: &[Event] = &[
        Event::WindowOpened(WindowInfo {
            id: WindowId(0),
            app_id: String::new(),
            title: String::new(),
            pid: 0,
            workspace: 0,
            geometry: Rectangle {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
            maximized: false,
            minimized: false,
            fullscreen: false,
            focused: false,
            attention: false,
        }),
        Event::WindowClosed(WindowId(0)),
        Event::WindowUpdated {
            id: WindowId(0),
            update: WindowUpdate {
                title: None,
                geometry: None,
                workspace: None,
                maximized: None,
                minimized: None,
                fullscreen: None,
                focused: None,
                mapped: None,
                attention: None,
            },
        },
        Event::WorkspaceSet {
            id: 0,
            active: false,
        },
        Event::WorkspaceList(Vec::new()),
        Event::AltTabState(AltTabState {
            active: false,
            entries: Vec::new(),
            index: 0,
        }),
        Event::ConfigReloaded(Appearance {
            bar_position: String::new(),
            bar_height: 0,
            corner_radius: 0,
            snap_gap: 0,
            palette: Palette {
                background: String::new(),
                foreground: String::new(),
                accent: String::new(),
            },
            wallpaper: None,
        }),
        Event::GestureBegan,
        Event::GestureEnded,
        Event::SwitchToggled { lid_closed: false },
        Event::SessionLockChanged(false),
        Event::ShortcutsInhibited(false),
        Event::PressedOutside,
        Event::StartMenuRequested,
        Event::TrayRequested,
        Event::StartMenuDismissed,
        Event::ScreensChanged,
    ];

    /// Pins the wire contract the shell's `CompositorProxy::spawn_app`
    /// calls into (pinned on that side by `compositor_client.rs`'s
    /// `spawn_app_member_matches_the_compositor_interface`): member
    /// `SpawnApp` taking one string and returning one bool. Generated from
    /// the live interface object, not a repeated literal -- a method rename
    /// or signature change fails here instead of degrading to a silent
    /// no-method call (every launch reporting `false`) at runtime.
    #[test]
    fn spawn_app_is_exposed_as_spawn_app_with_string_in_bool_out() {
        let (cmd_tx, _cmd_rx) = crossbeam_channel::unbounded();
        let (_held, wake) =
            std::os::unix::net::UnixStream::pair().expect("wake pair for interface probe");
        let iface = CompositorInterface {
            cmd_tx,
            wake,
            reply_budget: SESSION_LOCK_REPLY_BUDGET,
            locker_socket: Default::default(),
        };
        let mut xml = String::new();
        iface.introspect_to_writer(&mut xml, 0);
        for member in ["SpawnApp", "OpenSettings"] {
            let method = xml
                .split("<method")
                .find(|chunk| chunk.contains(&format!("name=\"{member}\"")))
                .unwrap_or_else(|| panic!("{member} member present in introspection XML: {xml}"));
            let body = &method[..method.find("</method>").unwrap_or(method.len())];
            assert!(
                body.contains("type=\"s\"") && body.contains("direction=\"in\""),
                "{member} takes one string in-arg: {body}"
            );
            assert!(
                body.contains("type=\"b\"") && body.contains("direction=\"out\""),
                "{member} returns one bool out-arg: {body}"
            );
        }
    }

    /// Programs are built against this, as the shell is against `SpawnApp`.
    #[test]
    fn open_with_has_the_signature_of_the_contract() {
        let (cmd_tx, _commands) = crossbeam_channel::unbounded();
        let (_held, wake) = std::os::unix::net::UnixStream::pair().expect("a pair");
        let iface = CompositorInterface {
            cmd_tx,
            wake,
            reply_budget: SESSION_LOCK_REPLY_BUDGET,
            locker_socket: Default::default(),
        };
        let mut xml = String::new();
        iface.introspect_to_writer(&mut xml, 0);
        let method = xml.split("<method").find(|it| it.contains("\"OpenWith\""));
        let method = method.expect("the method").split("</method>").next();
        let types = method.expect("its end").split("type=\"").skip(1);
        let types: Vec<_> = types.filter_map(|it| it.split('"').next()).collect();
        assert_eq!(types, ["s", "as", "t", "y", "u"]);
    }

    /// One that the loop does not get to in time has failed, and is over when the loop does.
    // Mutation check: hand on another time than the caller's.
    #[test]
    fn files_that_a_hung_loop_does_not_get_to_are_not_opened_later() {
        let (cmd_tx, commands) = crossbeam_channel::unbounded();
        let (_held, wake) = std::os::unix::net::UnixStream::pair().expect("a pair");
        let iface = CompositorInterface {
            cmd_tx,
            wake,
            reply_budget: SESSION_LOCK_REPLY_BUDGET,
            locker_socket: Default::default(),
        };
        let until = Expiry::after(Duration::from_millis(50));
        let late = iface.open_until("view".into(), vec!["file:///a".into()], until)();
        assert_eq!(late, (OpenOutcome::Late as u8, 0));
        let command = commands.try_recv();
        assert!(matches!(command, Ok(DbCommand::OpenWith { until, .. }) if until.left().is_none()));
    }

    /// Whoever asks hears that the session ends only if the loop has taken it. One that hangs
    /// finds a request that is over.
    // Mutation check: answer once it is on its way.
    #[test]
    fn a_logout_that_a_hung_loop_does_not_get_to_has_failed() {
        let (cmd_tx, commands) = crossbeam_channel::unbounded();
        let (_held, wake) = std::os::unix::net::UnixStream::pair().expect("a pair");
        let iface = CompositorInterface {
            cmd_tx,
            wake,
            reply_budget: SESSION_LOCK_REPLY_BUDGET,
            locker_socket: Default::default(),
        };
        let late = iface.quit_until(Expiry::after(Duration::from_millis(50)));
        assert!(
            matches!(late, Err(zbus::fdo::Error::TimedOut(_))),
            "{late:?}"
        );
        let Ok(DbCommand::Quit(until, _)) = commands.try_recv() else {
            panic!("it was not asked for");
        };
        assert_eq!(until.left(), None);

        std::thread::spawn(move || {
            if let Ok(DbCommand::Quit(_, reply)) = commands.recv() {
                let _ = reply.send(());
            }
        });
        iface.quit_until(Expiry::of_now()).expect("it is taken");
    }

    /// Pins what the shell's `compositor_client::ask_layout` calls.
    #[test]
    fn the_layout_is_exposed_as_screen_layout() {
        let (cmd_tx, _cmd_rx) = crossbeam_channel::unbounded();
        let (_held, wake) = std::os::unix::net::UnixStream::pair().expect("a wake pair");
        let iface = CompositorInterface {
            cmd_tx,
            wake,
            reply_budget: Duration::from_millis(1),
            locker_socket: Default::default(),
        };
        let mut xml = String::new();
        iface.introspect_to_writer(&mut xml, 0);
        let mut methods = xml.split("<method");
        let method = methods
            .find(|method| method.contains("name=\"ScreenLayout\""))
            .expect("the method");
        assert!(
            method.contains("type=\"(a(iiii)au)\" direction=\"out\""),
            "{method}"
        );
        assert!(iface.screen_layout().is_err(), "a loop that hangs");
    }

    /// Pins the wire member `icedtea-session logout` calls into: member `Quit`
    /// taking until when it holds and returning none. Generated from the live
    /// interface object, not a repeated literal — removing or renaming the
    /// method fails here instead of degrading to a silent no-method call
    /// (logout doing nothing) at runtime.
    #[test]
    fn quit_is_exposed_as_quit_with_an_expiry() {
        let (cmd_tx, _cmd_rx) = crossbeam_channel::unbounded();
        let (_held, wake) =
            std::os::unix::net::UnixStream::pair().expect("wake pair for interface probe");
        let iface = CompositorInterface {
            cmd_tx,
            wake,
            reply_budget: SESSION_LOCK_REPLY_BUDGET,
            locker_socket: Default::default(),
        };
        let mut xml = String::new();
        iface.introspect_to_writer(&mut xml, 0);
        let method = xml
            .split("<method")
            .find(|chunk| chunk.contains("name=\"Quit\""))
            .expect("Quit member present in introspection XML: {xml}");
        let body = &method[..method.find("</method>").unwrap_or(method.len())];
        assert!(
            body.matches("direction=\"in\"").count() == 1
                && body.contains("type=\"t\"")
                && !body.contains("direction=\"out\""),
            "Quit takes an expiry and returns nothing: {body}"
        );
    }

    /// Pins the wire member `icedtea-session`'s `WmClient` calls into
    /// (A3): member `IsLocked` taking no arguments and returning one bool.
    /// Generated from the live interface object, not a repeated literal —
    /// removing or renaming the method fails here instead of degrading to a
    /// silent no-method call at runtime.
    #[test]
    fn is_locked_is_exposed_as_is_locked_with_bool_out() {
        let (cmd_tx, _cmd_rx) = crossbeam_channel::unbounded();
        let (_held, wake) =
            std::os::unix::net::UnixStream::pair().expect("wake pair for interface probe");
        let iface = CompositorInterface {
            cmd_tx,
            wake,
            reply_budget: SESSION_LOCK_REPLY_BUDGET,
            locker_socket: Default::default(),
        };
        let mut xml = String::new();
        iface.introspect_to_writer(&mut xml, 0);
        let method = xml
            .split("<method")
            .find(|chunk| chunk.contains("name=\"IsLocked\""))
            .expect("IsLocked member present in introspection XML: {xml}");
        let body = &method[..method.find("</method>").unwrap_or(method.len())];
        assert!(
            !body.contains("direction=\"in\""),
            "IsLocked takes no arguments: {body}"
        );
        assert!(
            body.contains("type=\"b\"") && body.contains("direction=\"out\""),
            "IsLocked returns one bool out-arg: {body}"
        );
    }

    /// `CompositorInterface::is_locked` delegates to the existing
    /// `DbCommand::SessionLocked` round-trip: it sends that command and
    /// returns the bool the compositor loop answers with. Exercised here by
    /// answering the command from a second thread while the interface
    /// method blocks on the reply, which is exactly the production hand-off
    /// minus the bus.
    #[test]
    fn is_locked_delegates_to_the_session_locked_round_trip() {
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded();
        let (_held, wake) =
            std::os::unix::net::UnixStream::pair().expect("wake pair for interface probe");
        let iface = CompositorInterface {
            cmd_tx,
            wake,
            reply_budget: SESSION_LOCK_REPLY_BUDGET,
            locker_socket: Default::default(),
        };

        let answer =
            std::thread::spawn(move || match cmd_rx.recv_timeout(Duration::from_secs(5)) {
                Ok(DbCommand::SessionLocked { reply }) => {
                    let _ = reply.send(true);
                }
                other => panic!("expected DbCommand::SessionLocked, got {other:?}"),
            });

        assert!(
            iface.is_locked(),
            "is_locked must return the bool the loop answered with"
        );
        answer.join().expect("round-trip thread must not panic");
    }

    /// Review finding (DoS): `IsLocked` must not block forever on a
    /// wedged-but-alive loop. The budget is injectable, so this drives the
    /// *production* `is_locked` call site with a 50ms budget instead of its
    /// 5s one -- a regression reverting `is_locked` to an unbounded `recv()`
    /// (or dropping the field) now hangs/fails here rather than passing on a
    /// helper the call site no longer uses.
    #[test]
    fn is_locked_times_out_to_false_without_an_answer() {
        let (cmd_tx, _cmd_rx) = crossbeam_channel::unbounded();
        let (_held, wake) =
            std::os::unix::net::UnixStream::pair().expect("wake pair for interface probe");
        let iface = CompositorInterface {
            cmd_tx,
            wake,
            reply_budget: Duration::from_millis(50),
            locker_socket: Default::default(),
        };

        let start = std::time::Instant::now();
        assert!(
            !iface.is_locked(),
            "a never-answered SessionLocked must read as false"
        );
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "timeout-means-false must return at its budget, not hang"
        );
    }

    /// A live round-trip for A3's lock surface over a *private* `dbus-daemon`
    /// this test owns. The harness's M4.4 test in `client_protocol.rs` drives
    /// `DbCommand` directly and reads the in-process `SeqEvent` channel -- it
    /// never touches zbus. This serves the real `CompositorInterface` and calls
    /// the real emitter arm (`emit_event`) over zbus, asserting `IsLocked` both
    /// polarities and `SessionLockChanged` both polarities as a subscriber
    /// would see them, then walks `ALL_EVENTS` so every known variant is proven
    /// to emit. The match rule is sender-scoped to this service's unique name,
    /// so the developer's ambient session bus is never touched and a parallel
    /// test cannot be observed (or race this one). Skips loudly (`LEXSKIP:`)
    /// when no `dbus-daemon` is on `PATH`.
    ///
    /// No `request_name`: the interface is served on this test's own
    /// unique-name connection, so it never races a real compositor (or a
    /// parallel test) for `org.icedtea.Compositor`.
    #[test]
    fn is_locked_and_session_lock_changed_round_trip_over_a_session_bus() {
        let Some(bus) = PrivateBus::spawn() else {
            eprintln!(
                "LEXSKIP: is_locked_and_session_lock_changed_round_trip_over_a_session_bus \
                 — no dbus-daemon (could not start a private session bus)"
            );
            return;
        };
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded();
        let (_held, wake) =
            std::os::unix::net::UnixStream::pair().expect("wake pair for interface probe");
        // `serve_at`, not `object_server().at` afterwards: that one returns
        // before the connection listens for calls, and a call that beats it
        // is never answered.
        let service_conn = icedtea_bus::connect(
            zbus::connection::Builder::address(bus.address.as_str()).serve_at(
                COMPOSITOR_PATH,
                CompositorInterface {
                    cmd_tx,
                    wake,
                    reply_budget: SESSION_LOCK_REPLY_BUDGET,
                    locker_socket: Default::default(),
                },
            ),
        )
        .expect("service connects to the private bus");
        let client_conn =
            icedtea_bus::connect(zbus::connection::Builder::address(bus.address.as_str()))
                .expect("client connects to the private bus");

        // Answer each `SessionLocked` in the order the test asks; default
        // false if the test under-feeds (never hang the dispatch thread).
        let (answers_tx, answers_rx) = crossbeam_channel::unbounded::<bool>();
        let _answer = std::thread::spawn(move || {
            while let Ok(cmd) = cmd_rx.recv() {
                if let DbCommand::SessionLocked { reply } = cmd {
                    let _ = reply.send(answers_rx.try_recv().unwrap_or(false));
                }
            }
        });

        // Scope the subscription to this service's unique name, so only this
        // test's signals are observed even if the bus were shared.
        let service_name = service_conn
            .unique_name()
            .expect("service unique name")
            .to_string();
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface(COMPOSITOR_IFACE)
            .path(COMPOSITOR_PATH)
            .sender(service_name.clone())
            .build()
            .expect("sender");
        let mut signals = icedtea_bus::MessageIterator::for_match_rule(
            rule,
            &client_conn,
            std::num::NonZeroUsize::new(64),
        )
        .expect("subscribe to this service's signals");

        answers_tx.send(false).expect("queue unlocked answer");
        answers_tx.send(true).expect("queue locked answer");

        let is_locked = |conn: &Connection| -> bool {
            conn.call_method(
                Some(service_name.as_str()),
                COMPOSITOR_PATH,
                Some(COMPOSITOR_IFACE),
                "IsLocked",
                &(),
            )
            .expect("IsLocked round-trip")
            .body()
            .deserialize()
            .expect("IsLocked bool reply")
        };

        assert!(
            !is_locked(&client_conn),
            "IsLocked must report the queued false"
        );

        // Drive the production emitter arm, not a copy of its body.
        emit_event(&service_conn, 1, &Event::SessionLockChanged(true)).expect("emit locked");
        let msg = signals
            .next()
            .expect("subscription ended before SessionLockChanged(true)")
            .expect("SessionLockChanged(true) message");
        let (seq, locked): (u64, bool) = msg
            .body()
            .deserialize()
            .expect("SessionLockChanged body is (seq, locked)");
        assert!(seq > 0, "signal carries its sequence number");
        assert!(locked, "first signal must be SessionLockChanged(true)");

        assert!(
            is_locked(&client_conn),
            "IsLocked must report the queued true"
        );

        emit_event(&service_conn, 2, &Event::SessionLockChanged(false)).expect("emit unlocked");
        let msg = signals
            .next()
            .expect("subscription ended before SessionLockChanged(false)")
            .expect("SessionLockChanged(false) message");
        let (_seq, locked): (u64, bool) = msg
            .body()
            .deserialize()
            .expect("SessionLockChanged body is (seq, locked)");
        assert!(!locked, "second signal must be SessionLockChanged(false)");

        // Guard: every currently-known `Event` variant emits a real signal
        // through `emit_event`'s production arm. A variant left on the
        // wildcard (name `UnknownEvent`, no emission) fails the first
        // assertion; a wired variant that forgets to emit fails the read.
        for (seq, event) in (3u64..).zip(ALL_EVENTS.iter()) {
            let expected = event_signal_name(event);
            assert_ne!(
                expected, "UnknownEvent",
                "Event variant {event:?} has no wired signal name"
            );
            emit_event(&service_conn, seq, event)
                .unwrap_or_else(|err| panic!("emit_event({event:?}) failed: {err}"));
            let msg = signals
                .next()
                .unwrap_or_else(|| panic!("no signal observed for {event:?}"))
                .unwrap_or_else(|err| panic!("signal error for {event:?}: {err}"));
            assert_eq!(
                msg.header().member().map(|m| m.as_str()),
                Some(expected),
                "emit_event({event:?}) emitted the wrong member"
            );
        }
    }

    /// Pure (no-bus) guard for `event_signal_name`: every known `Event`
    /// variant must name a real signal, never the `UnknownEvent` wildcard
    /// sentinel. This is the half that runs on hosts without `dbus-daemon`;
    /// the live-bus test above proves the same variants actually emit.
    #[test]
    fn every_known_event_variant_maps_to_a_named_signal() {
        for event in ALL_EVENTS {
            let name = event_signal_name(event);
            assert_ne!(
                name, "UnknownEvent",
                "Event variant {event:?} fell through to the wildcard; wire it \
                 into `event_signal_name` and `emit_event`"
            );
            assert!(!name.is_empty(), "signal name for {event:?} is empty");
        }
    }

    /// The sender-credential gate is a plain UID equality: same UID is
    /// allowed, any other UID is not. The D-Bus plumbing around it
    /// (`caller_credential`'s round trip) is covered by the live tests; this pins
    /// the policy itself.
    #[test]
    fn sender_uid_gate_allows_only_the_same_uid() {
        assert!(sender_uid_allowed(1000, 1000));
        assert!(sender_uid_allowed(0, 0));
        assert!(!sender_uid_allowed(1000, 1001));
        assert!(!sender_uid_allowed(0, 1000));
        // The process can always resolve its own UID from
        // `/proc/self/status` -- a `None` here would fail-closed every
        // local call, including the shell's.
        assert!(
            current_uid().is_some(),
            "own UID must be resolvable or every same-user call denies itself"
        );
        // An unresolvable sender denies: no bus name can answer this, with
        // or without a live session bus (no bus: `Connection::session()`
        // fails; live bus: the daemon errors on the unknown name).
        assert_eq!(
            caller_credential(":1.icedtea-nonexistent-sender", "UnixUserID"),
            None
        );
    }

    #[test]
    fn event_names_match_interface() {
        assert_eq!(
            event_signal_name(&Event::WindowOpened(sample_info())),
            "WindowOpened"
        );
        assert_eq!(
            event_signal_name(&Event::WindowClosed(WindowId(1))),
            "WindowClosed"
        );
        assert_eq!(
            event_signal_name(&Event::ConfigReloaded(default_appearance())),
            "ConfigReloaded"
        );
        // Fix-round addition: the brief's own Step-1 sample only exercised
        // 3 of the `Event` variants known at the time; the rest are named
        // here too. This pins the *literal* names; the non-exhaustive guard
        // is `every_known_event_variant_maps_to_a_named_signal` below, which
        // walks `ALL_EVENTS` so a variant left on the wildcard fails rather
        // than passing silently (the old comment's "every match arm has a
        // passing assertion" stopped being true once `Event` gained
        // `#[non_exhaustive]`).
        assert_eq!(
            event_signal_name(&Event::WindowUpdated {
                id: WindowId(1),
                update: WindowUpdate::default()
            }),
            "WindowUpdated"
        );
        assert_eq!(
            event_signal_name(&Event::WorkspaceSet {
                id: 0,
                active: true
            }),
            "WorkspaceSet"
        );
        assert_eq!(
            event_signal_name(&Event::WorkspaceList(vec![WorkspaceInfo {
                id: 0,
                name: "1".into()
            }])),
            "WorkspaceList"
        );
        assert_eq!(
            event_signal_name(&Event::AltTabState(AltTabState {
                active: true,
                entries: vec![],
                index: 0
            })),
            "AltTabState"
        );
        // M7: every new `Event` variant needs a name mapping too -- same
        // rule as the fix-round addition above.
        assert_eq!(event_signal_name(&Event::GestureBegan), "GestureBegan");
        assert_eq!(event_signal_name(&Event::GestureEnded), "GestureEnded");
        assert_eq!(
            event_signal_name(&Event::SwitchToggled { lid_closed: true }),
            "SwitchToggled"
        );
        assert_eq!(
            event_signal_name(&Event::SwitchToggled { lid_closed: false }),
            "SwitchToggled"
        );
        // A3: the lock-state signal, both polarities.
        assert_eq!(
            event_signal_name(&Event::SessionLockChanged(true)),
            "SessionLockChanged"
        );
        assert_eq!(
            event_signal_name(&Event::SessionLockChanged(false)),
            "SessionLockChanged"
        );
    }

    fn sample_info() -> WindowInfo {
        WindowInfo {
            id: WindowId(1),
            app_id: "a".into(),
            title: "t".into(),
            pid: 1,
            workspace: 0,
            geometry: Rectangle {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            },
            maximized: false,
            minimized: false,
            fullscreen: false,
            focused: true,
            attention: false,
        }
    }
    fn default_appearance() -> Appearance {
        Appearance {
            bar_position: "bottom".into(),
            bar_height: 42,
            corner_radius: 8,
            snap_gap: 8,
            palette: icedtea_contract::Palette {
                background: "#000000".into(),
                foreground: "#ffffff".into(),
                accent: "#0000ff".into(),
            },
            wallpaper: None,
        }
    }
}
