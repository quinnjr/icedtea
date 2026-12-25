//! The compositor's own state: `State` owns the window model
//! (`WindowManager`) and configuration, and fans out `contract::Event`s
//! produced by model mutations onto a crossbeam channel for the D-Bus side
//! to consume.
//!
//! This is the model-only shape of `State`, mid-port (wlr-port milestone 1,
//! task 4): every push out to a client goes through `wayland: Wayland`
//! (`wayland.rs`) rather than through smithay's `Space`/`ToplevelSurface`
//! types directly, so this file has no compositor-library dependency at
//! all. `Wayland`'s methods are no-ops until task 5 backs them with `wlr`;
//! until then every mutation here behaves exactly as it does in any test
//! that never binds a toplevel.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::PoisonError;

use std::time::Instant;

use icedtea_contract::{AltTabState, Event, Rectangle, SeqEvent, WindowId};
use icedtea_icons::entry;
use icedtea_registry::Registry;
use icedtea_registry_schema::Config;
use icedtea_registry_schema::behavior::{parse_spawn_argv, terminal_argv};
use icedtea_registry_schema::displays;
// `SeatHandler` for the M7 test-hook arms in `handle_command`, which drive
// the real touch/gesture notifications (`touch_cancelled`,
// `gesture_began/ended`) on the loop thread.
use wlr::SeatHandler;

use crate::arrangement::{Arrangement, Asked};
use crate::input;
use crate::layout::{self, SnapZone};
use crate::lock::LockKey;
use crate::render::{self, WallpaperState};
use crate::window::WindowManager;

/// The model's placeholder toplevel size: staged as both the new window's
/// frame geometry and the client's first configure, until the client's own
/// first commit says otherwise. One constant rather than the literal
/// `(640, 400)` repeated at each site (`new_toplevel`'s cascade placement,
/// `initial_commit`'s configure, and the test that asserts on it) so the
/// three/four call sites cannot drift apart from each other.
pub const PLACEHOLDER_SIZE: (i32, i32) = (640, 400);

/// Sentinel [`LayerEntry::output`] value meaning "no output existed at
/// all when this surface was announced" (review finding M5). `u32::MAX`
/// rather than `0`: `next_output_index` starts at `0` and only
/// increments, so `0` is a real, common output index the very first
/// hotplugged output takes, while reaching `u32::MAX` real outputs is not
/// a case this process will ever see -- the same "far outside the real
/// id space" reasoning [`wlr::LayerSurfaceId::dangling_for_test`] uses
/// for its own sentinel.
const NO_OUTPUT: u32 = u32::MAX;

/// Output geometry information (simplified from smithay's `Output`).
pub struct OutputSurface {
    pub geometry: icedtea_contract::Rectangle,
    /// `geometry` shrunk by any exclusive-zone layer surfaces anchored to
    /// this output's edges. Equal to `geometry` when none reserve space.
    /// Maintained solely by [`State::arrange_layers`]; every placement
    /// consumer that means "the space windows may occupy" (tiling,
    /// maximize) reads this instead of `geometry` -- fullscreen is the one
    /// exception, since it covers panels by definition.
    pub usable: icedtea_contract::Rectangle,
    /// The output's connector name (`wlr::Output::name()`), the stable key a
    /// persisted [`icedtea_contract::DisplayConfig`] is matched against on
    /// connect/hotplug and the reverse lookup
    /// `OutputHandler::output_configuration_applied` uses to map an
    /// [`wlr::AppliedHead`]'s name back to an output index. Empty for the
    /// unit-test outputs built straight through [`Self::new`], and for the
    /// rare wlroots output not yet named.
    pub name: String,
    /// The output's committed scale (`wlr::Output::set_scale`), mirrored here
    /// because wlroots exposes no getter and the value is needed off the live
    /// handler — specifically by [`State::primary_output_scale`], which the M4
    /// HiDPI DPI-hint export reads to pick `Xft.dpi = 96 * integer_scale`.
    /// Defaults to `1.0` for the unit-test outputs built through [`Self::new`];
    /// `new_output` records the real applied scale on a live output.
    pub scale: f64,
    /// Where clients were last told that it is, and how large it was then. They repeat that place
    /// of an output that they do not mean to move.
    pub told: Rectangle,
    /// `geometry`, `usable` and the gap at the edges as they were when the windows were last
    /// placed by them, see [`State::settle_windows`]. `None` for an output that has no windows yet.
    pub settled: Option<(Rectangle, Rectangle, i32)>,
}

/// What a window that is maximized or snapped goes back to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Floating {
    pub geometry: Rectangle,
    /// Where it is snapped to, unless it is maximized.
    pub snapped: Option<SnapZone>,
}

impl OutputSurface {
    /// Construct with no exclusive zones yet reserved -- `usable` starts
    /// equal to `geometry`, exactly as `create_output` documents. The name is
    /// empty; `new_output` records the real connector name on the live output
    /// once one exists (see the field doc). Scale starts at the `1.0` identity.
    pub fn new(geometry: icedtea_contract::Rectangle) -> Self {
        Self {
            geometry,
            usable: geometry,
            name: String::new(),
            scale: 1.0,
            told: geometry,
            settled: None,
        }
    }

    /// Where clients were last told that it is.
    fn told_at(&self) -> (i32, i32) {
        (self.told.x, self.told.y)
    }
}

/// The model's own record of a wlr-layer-shell surface: everything
/// [`State::arrange_layers`] and [`State::configure_layer`] need, kept in
/// the model rather than re-read from the library's `LayerSurface` handle on
/// every arrangement pass -- the handle only lives for the duration of one
/// handler call (see [`wlr::LayerSurface`]'s own doc), so anything an
/// unrelated later call (a different surface's commit, a hotplug) needs has
/// to be copied out while the handle is live. Updated wholesale on every
/// `layer_surface_commit`, since wlr-layer-shell clients routinely re-anchor
/// or resize their exclusive zone after mapping.
pub struct LayerEntry {
    /// The model output index (`State::outputs`' key) this surface is
    /// placed on. Resolved once, at `new_layer_surface`, from
    /// [`wlr::LayerSurface::output_id`] via `output_ids`, falling back to
    /// `output_for_pointer` -- see `new_layer_surface`'s own doc. May be
    /// `NO_OUTPUT`, a sentinel meaning "no output existed at all when
    /// this surface was announced" (review finding M5); every reader that
    /// looks it up in `self.outputs` already treats a miss as "nothing to
    /// do yet", which is exactly right for the sentinel too, and
    /// `State::resolve_orphaned_layers` re-homes it the moment any output
    /// exists.
    pub output: u32,
    /// This entry's position in a total, stable order across every layer
    /// surface this compositor has ever announced -- assigned once, at
    /// `new_layer_surface`, from `State::next_layer_sequence`.
    ///
    /// Exists only for [`State::configure_layer`]'s N6 fix: two
    /// same-edge, same-output panels must not draw on top of each other,
    /// which needs a deterministic placement order, and
    /// [`wlr::LayerSurfaceId`] has no such order exposed (`Hash`/`Eq`
    /// only, and its inner value is `pub(crate)` to the `wlr` crate, not
    /// this one) -- so this crate mints its own rather than one it cannot
    /// read.
    pub sequence: u64,
    /// Carried for the model's own record; not consumed by
    /// [`State::arrange_layers`]/[`State::configure_layer`] -- the crate
    /// itself reparents this surface's scene node into the right band
    /// whenever a commit reports a different layer
    /// (`Runtime::reparent_layer_surface_if_changed`), so nothing here has
    /// to act on a change to it.
    pub layer: wlr::Layer,
    pub anchor: wlr::Anchor,
    /// The raw value from [`wlr::LayerSurface::exclusive_zone`]: `0` or
    /// negative means "reserve nothing" (any negative value additionally
    /// asks not to be moved to avoid occlusion, which this compositor's
    /// manual placement has no use for); only a positive value reserves
    /// space in [`State::arrange_layers`].
    pub exclusive: i32,
    /// The client's last-requested size (`0` on either axis means "the
    /// compositor decides" for that axis) -- the input `configure_layer`'s
    /// placement rule reads, not the size that method actually chose.
    pub size: (u32, u32),
    /// Whether this surface currently wants keyboard focus
    /// ([`wlr::LayerSurface::keyboard_interactive`]). `false` until the
    /// surface's first commit populates it (see that accessor's own
    /// timing doc) -- `new_layer_surface` always inserts `false` here.
    pub interactive: bool,
    /// Whether this surface is currently mapped (has a buffer and is on
    /// screen). `false` at `new_layer_surface` (review finding J2: a
    /// surface that never mapped, or that unmapped and is waiting to
    /// remap, must not reserve space); flipped by
    /// `layer_surface_mapped`/`layer_surface_unmapped`.
    /// [`State::arrange_layers`]'s fold skips every `!mapped` entry.
    pub mapped: bool,
    /// The `(width, height, x, y)` [`State::configure_layer`] most
    /// recently computed for this surface, or `None` before its first
    /// call. Set just before the runtime-gated
    /// `configure_layer_surface`/`set_layer_surface_position` calls, not
    /// only after they run, so this is testable without a live
    /// `wlr::Runtime` attached (every unit test in this file) -- in
    /// production a runtime is always attached by the time any handler
    /// runs, so this never records a placement that was not actually put
    /// on the wire. Re-review finding Minor-1's storm guard: `configure_layer`
    /// compares its freshly computed placement against this before doing
    /// anything else, so calling it again with an unchanged input --
    /// which `arrange_layers` now does for every mapped panel on every
    /// pass -- costs one comparison rather than a wire round trip.
    pub last_configured: Option<(u32, u32, i32, i32)>,
    /// The client's requested margin, `(top, right, bottom, left)` --
    /// wlr-layer-shell's own field order -- captured on every commit
    /// ([`wlr::LayerSurface::margin`]) and bounded by [`clamp_margin`].
    /// Placement insets each anchored edge by it
    /// ([`State::compute_layer_placement`]), and an exclusive zone reserves
    /// its edge's margin too ([`fold_exclusive_zone`]).
    pub margin: (i32, i32, i32, i32),
}

/// What a popup hangs off, in model terms.
///
/// The library's own `wlr::PopupParent` says the same thing in library terms;
/// this is its model translation, made once in `new_popup` so nothing past
/// the handler boundary has to resolve a `ToplevelId` again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PopupHost {
    Window(WindowId),
    Layer(wlr::LayerSurfaceId),
    Popup(crate::wayland::PopupKey),
}

/// The bottom of a popup chain -- never a popup.
///
/// Every placement, focus and dismissal decision is taken against this rather
/// than against the immediate host: a menu three levels deep is still
/// constrained to *its window's* output, and focus still returns to *its
/// window* when the chain ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PopupRoot {
    Window(WindowId),
    Layer(wlr::LayerSurfaceId),
}

/// The model's own record of one live xdg-popup.
///
/// Same reasoning as [`LayerEntry`]: the library's `wlr::Popup` handle only
/// lives for the duration of one handler call, so everything a later,
/// unrelated call needs (a window move re-running placement, a click looking
/// for the topmost popup, a destroy deciding whether the chain has emptied)
/// is copied out while the handle is live.
pub struct PopupEntry {
    /// The immediate parent -- a window, a layer surface, or another popup.
    pub host: PopupHost,
    /// The chain's bottom, resolved once at record time. Never re-derived:
    /// the host may die before this popup does.
    pub root: PopupRoot,
    /// The model output index the root sits on, or `NO_OUTPUT` when the
    /// root had no output at record time -- exactly [`LayerEntry::output`]'s
    /// convention, and every reader treats a miss the same way.
    pub output: u32,
    /// This popup's position in a total, stable creation order across every
    /// popup this compositor has ever announced. The z-order tiebreak among
    /// siblings, and the sort key `popup_chain` orders by.
    pub sequence: u64,
    /// The client sent `xdg_popup.grab`. Observed, never driven: wlroots owns
    /// the grab's whole lifetime (contract §1.6).
    pub grabbing: bool,
    /// It was given the keyboard, and the grab is not over.
    took_keyboard: bool,
    /// Whether the popup currently has a buffer on screen.
    pub mapped: bool,
    /// Where the popup is, in its `root`'s surface coordinates. Committed
    /// state, refreshed on map and after every reconfigure -- see
    /// `Wayland::popup_geometry`'s doc for why that is the right reading for
    /// `popup_at_point`.
    pub geometry: Rectangle,
}

/// How little of an output at `place` a window at `frame` has, to compare outputs by. The least is
/// that its center is on it, next that more of it is, and then that it is nearer.
fn remoteness(frame: Rectangle, place: Rectangle) -> (i64, i128) {
    let center = (frame.x + frame.width / 2, frame.y + frame.height / 2);
    if place.contains(center.0, center.1) {
        return (i64::MIN, 0);
    }
    // How far the two reach into each other; less than 0 is a gap.
    let reach = |at: i32, size: i32, from: i32, all: i32| {
        let [at, size, from, all] = [at, size, from, all].map(i64::from);
        (at + size).min(from + all) - at.max(from)
    };
    let x = reach(frame.x, frame.width, place.x, place.width);
    let y = reach(frame.y, frame.height, place.y, place.height);
    let gap = |reach: i64| i128::from(reach.min(0)).pow(2);
    (-(x.max(0) * y.max(0)), gap(x) + gap(y))
}

/// Shrink `rect` by one layer entry's positive exclusive zone along
/// whichever single edge it is anchored to: `top`-anchored (regardless of
/// whether `left`/`right` are also set -- "single edge or
/// edge+both-perpendicular" both carve the same way) shrinks the top,
/// `bottom` the bottom, `left` the left, `right` the right.
/// `exclusive <= 0` reserves nothing, per wlr-layer-shell's own
/// definition (see [`LayerEntry::exclusive`]'s doc), and a surface
/// anchored to both edges of an axis at once (e.g. `top` and `bottom`)
/// has no single edge to carve into and is left unchanged -- the same
/// "nothing sane to do" case [`State::configure_layer`]'s placement rule
/// falls back to centering for.
///
/// A free function rather than a method, and shared by
/// [`State::arrange_layers`] (folding every output's `usable`) and
/// [`State::usable_before`] (a single panel's own placement base): the
/// two calls need to compute an identical fold, and a second
/// hand-written copy of this arithmetic is one more place for them to
/// drift apart.
///
/// H2: every arithmetic op here is saturating. `exclusive` is captured
/// (clamped) at `new_layer_surface`/`layer_surface_commit` before it ever
/// reaches this function, but this function has no way to enforce that on
/// its own -- and it folds over every mapped layer entry on every
/// `arrange_layers`/`usable_before` pass, so a second, defense-in-depth
/// guard here costs nothing and turns "two large-exclusive panels overflow
/// `rect.x`/`rect.y`" from a debug-build panic (release: silent i32
/// wraparound corruption) into a saturated, still-sane rect.
fn fold_exclusive_zone(
    mut rect: Rectangle,
    anchor: wlr::Anchor,
    exclusive: i32,
    margin: (i32, i32, i32, i32),
) -> Rectangle {
    if exclusive <= 0 {
        return rect;
    }
    // The reservation is the zone plus the surface's margin on the same
    // edge (wlroots' own reference compositor and sway both do this): a
    // bar inset 8px from the bottom with a 28px zone keeps windows 36px
    // clear, not 28px, or they would slide under it. Negative margins
    // reserve nothing extra.
    let (m_top, m_right, m_bottom, m_left) = margin;
    // Task 7 (N8/exclusive-edge), corrected post-review (2f04984's Major
    // finding): matches wlroots' own `wlr_layer_surface_v1_get_exclusive_
    // edge`, which is the protocol spec's own rule
    // (`wlr-layer-shell-unstable-v1.xml`'s `set_exclusive_zone` doc,
    // conformance-tested by WLCS's `is_positioned_to_accommodate_other_
    // surfaces_exclusive_zone`): a positive exclusive zone is only
    // meaningful -- reserves space at all -- for exactly two anchor
    // shapes per axis: anchored to **one edge alone** (e.g. `ANCHOR_TOP`
    // with no `left`/`right`), or anchored to **that edge plus both
    // perpendicular edges** (e.g. `TOP | LEFT | RIGHT`, spanning the
    // other axis). Anchored to only two perpendicular edges (a corner,
    // e.g. `TOP | LEFT`), only two parallel edges (e.g. `LEFT | RIGHT`
    // with neither `top` nor `bottom`), or all four edges: reserves
    // nothing, same as the protocol's own "treated the same as zero"
    // wording.
    //
    // `left == right` below means "both set, or both unset" -- i.e.
    // either the perpendicular axis fully spans (the second legal shape)
    // or is not anchored at all (the first legal shape); a corner like
    // `TOP | LEFT` has `left=true, right=false`, `left == right` is
    // `false`, and correctly falls through to no reservation.
    //
    // 2f04984 first tightened this from the pre-task-7 rule
    // (`anchor.top != anchor.bottom`, which correctly matched single-edge
    // but *also* wrongly matched corners) straight to requiring both
    // perpendicular edges unconditionally -- fixing the corner
    // over-reservation but silently dropping the single-edge-alone case
    // to zero reservation, a real regression for the single most common
    // panel shape (a bar anchored to one edge, spanning nothing else).
    // No test caught it: every exclusive-zone test until this fix used
    // `TOP | LEFT | RIGHT` (`top_panel_entry`). See
    // `a_single_edge_only_anchor_still_reserves_its_exclusive_zone` and
    // `a_corner_anchored_exclusive_zone_reserves_nothing`, which now both
    // pass against this rule.
    let (left, right, top, bottom) = (anchor.left, anchor.right, anchor.top, anchor.bottom);
    let with = |m: i32| exclusive.saturating_add(m.max(0));
    if top && !bottom && (left == right) {
        let zone = with(m_top);
        rect.y = rect.y.saturating_add(zone);
        rect.height = rect.height.saturating_sub(zone).max(0);
    } else if bottom && !top && (left == right) {
        rect.height = rect.height.saturating_sub(with(m_bottom)).max(0);
    } else if left && !right && (top == bottom) {
        let zone = with(m_left);
        rect.x = rect.x.saturating_add(zone);
        rect.width = rect.width.saturating_sub(zone).max(0);
    } else if right && !left && (top == bottom) {
        rect.width = rect.width.saturating_sub(with(m_right)).max(0);
    }
    rect
}

/// Bound a client's layer-surface margins (any `i32`, either sign) to the
/// output's extent, as [`clamp_exclusive_zone`] bounds its zone: placement
/// arithmetic then cannot overflow, and no margin can push a surface
/// further than a whole output away. `(top, right, bottom, left)`.
fn clamp_margin(margin: wlr::LayerMargin, output: Option<&OutputSurface>) -> (i32, i32, i32, i32) {
    let bound = output
        .map(|o| o.geometry.width.max(o.geometry.height))
        .unwrap_or(i32::MAX);
    let c = |m: i32| m.clamp(-bound, bound);
    (
        c(margin.top),
        c(margin.right),
        c(margin.bottom),
        c(margin.left),
    )
}

/// H2: bound a client-controlled exclusive zone to something sane before it
/// is stored, so two panels with pathological `exclusive_zone` requests (a
/// hostile or buggy client can request anything up to `i32::MAX`) cannot
/// together carve past an output's own extent -- the belt to
/// `fold_exclusive_zone`'s saturating-arithmetic suspenders. Clamped
/// against `max(output.width, output.height)`, since a zone only ever
/// folds a single axis and either axis's whole span is already generous
/// headroom for a real panel; `None` (no output resolved yet, e.g. the
/// [`NO_OUTPUT`] sentinel) leaves the value unclamped here and relies
/// entirely on the saturating fold. `exclusive <= 0` ("reserve nothing",
/// see [`LayerEntry::exclusive`]'s doc) passes through untouched -- only
/// the reservation itself is bounded, not the "don't reserve" sentinel
/// space.
fn clamp_exclusive_zone(exclusive: i32, output: Option<&OutputSurface>) -> i32 {
    if exclusive <= 0 {
        return exclusive;
    }
    let bound = output
        .map(|o| o.geometry.width.max(o.geometry.height))
        .unwrap_or(i32::MAX);
    exclusive.min(bound)
}

/// Whether [`State::sync_seat_focus`] must leave the seat's real keyboard
/// focus alone because an interactive layer surface still holds it --
/// review finding J3's guard, extracted as a pure function of `layer_focus`
/// and `layers` so its exact logic is unit-testable without a live
/// `wlr::Runtime` (`sync_seat_focus`'s tail, `wayland.keyboard_focus`, is a
/// no-op with none attached, which would make every branch of the guard
/// look identical to a test that could only observe side effects on
/// `wayland`).
///
/// `true` only when `layer_focus` names an entry that is still `mapped`:
/// a stale `layer_focus` (the entry unmapped or was removed without
/// going through `layer_surface_unmapped`/`destroyed` -- defensively,
/// should not happen, but this is the one guard standing between that and
/// a permanently dead keyboard) must not block the model's own focus from
/// ever being asserted again.
/// One `lower_*_to_bottom` call [`State::sync_wallpaper_nodes`] issues, in
/// the order it issues them.
///
/// Extracted (with [`wallpaper_lower_plan`]) purely so review finding C1's
/// ordering contract is *assertable*: `wlr` exposes no scene z-query, and
/// `BufferId`/`RectId` have no `dangling_for_test` constructor, so neither
/// the resulting stacking order nor the ids involved can be observed from a
/// test. What can be pinned is the sequence of lower calls the sync will
/// make, which is where the whole bug lived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LowerStep {
    /// The freshly created wallpaper node at this index in the caller's
    /// created-in-this-pass list.
    Wallpaper(usize),
    /// The boot-time full-output background rect (`lib.rs::run()`).
    Background,
}

/// Why an output is off.
///
/// In the order in which they are tried when no output is on, see
/// [`State::settle_stand_in`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum OffReason {
    /// It was powered off, and is powered on again.
    PoweredOff,
    /// It could not be switched on.
    Failed,
    /// The user disabled it in the settings. Only they enable it again.
    Disabled,
}

/// An output that is off.
#[derive(Debug, Clone)]
pub(crate) struct OffOutput {
    /// Its connector.
    pub(crate) name: String,
    pub(crate) why: OffReason,
    /// Where clients are told that it is. One that enables it there has not said where it
    /// wants it.
    told: (i32, i32),
}

/// Verdict of [`State::resolve_unique_disabled`] -- the name->id lookup a
/// re-enable performs against `off_outputs` (review finding #13).
enum DisabledLookup<K> {
    /// No disabled output carries this connector name.
    None,
    /// Exactly one does -- safe to rehydrate to this id.
    Unique(K),
    /// Two or more share the name (empty `""` names, or a genuine duplicate):
    /// rehydrating an arbitrary one could map the head to the WRONG output, so
    /// the caller refuses rather than guess.
    Ambiguous,
}

/// The order in which [`State::sync_wallpaper_nodes`] must lower the
/// `created` wallpaper nodes it just made, plus the background rect.
///
/// **The contract: the background rect is lowered LAST.** `lower_*_to_bottom`
/// moves its target to the very bottom of the band's children, so the last
/// call wins the bottom. Lowering a wallpaper node last (what the code did
/// before finding C1) buried it under the opaque background rect and the
/// wallpaper was never visible; lowering the background last leaves it at
/// the very bottom with the wallpaper immediately above it and everything
/// else above that.
///
/// Empty when nothing was created: an existing node is already correctly
/// stacked, and re-lowering the background for a pass that changed nothing
/// would be pure churn.
fn wallpaper_lower_plan(created: usize, has_background: bool) -> Vec<LowerStep> {
    if created == 0 {
        return Vec::new();
    }
    let mut plan: Vec<LowerStep> = (0..created).map(LowerStep::Wallpaper).collect();
    if has_background {
        plan.push(LowerStep::Background);
    }
    plan
}

/// Where a hidden bar is: off every output there can be.
const NOWHERE: (i32, i32) = (-1_000_000, -1_000_000);

/// One axis of a layer surface's placement: its size along that axis and
/// its position, from the two anchors on that axis, the client's
/// `desired` size (0 = "compositor decides"), and the usable box's
/// `origin`/`span` on that axis.
///
/// The wlr-layer-shell rule, per axis (review finding I3):
///
/// | anchors on the axis | size                        | position                          |
/// |---------------------|-----------------------------|-----------------------------------|
/// | both edges          | span the box                | box origin                        |
/// | exactly one edge    | `desired`, else 30px        | flush against the anchored edge   |
/// | neither edge        | `desired`, else span the box| centered (origin when it spans)   |
///
/// The three fallbacks are each the protocol's own answer to a 0 the
/// client left for the compositor to choose: an axis anchored to both
/// edges *must* span it (a 0 there is not merely allowed but expected);
/// an axis anchored to exactly one edge is a panel's thickness, where 30px
/// is this compositor's house default; an axis anchored to neither with no
/// desired size is the protocol's fill case (all-four-anchors and
/// zero-anchors lockers/launchers alike) and gets the whole usable box
/// rather than an arbitrary 200px.
///
/// Worked examples: a `TOP|LEFT|RIGHT` 800x30 panel gets `(800, box.x)`
/// horizontally (both edges) and `(30, box.y)` vertically (one edge,
/// desired honored) -- unchanged from before. A `TOP|RIGHT` 300x100
/// notification gets `(300, box.x + box.width - 300)` and `(100, box.y)`:
/// its own size, flush into the corner. A four-edge-anchored 0x0 locker
/// gets the whole box on both axes.
fn layer_axis_placement(
    start: bool,
    end: bool,
    desired: u32,
    origin: i32,
    span: i32,
) -> (i32, i32) {
    // Finding 7, security: `desired` is client-controlled and otherwise
    // casts straight to `i32` -- a value at or past `i32::MAX` would wrap
    // negative on the cast, handing a negative "size" into the arithmetic
    // below. Clamped to the output's own span first: no legitimate panel
    // needs to claim more than the box it is being placed in.
    let desired = desired.min(span.max(0) as u32);
    let size = if start && end {
        span
    } else if desired != 0 {
        desired as i32
    } else if start || end {
        30
    } else {
        span
    };
    let pos = if start || (start == end && size >= span) {
        origin
    } else if end {
        origin + span - size
    } else {
        origin + (span - size) / 2
    };
    (size, pos)
}

/// Whether surfaces on `layer` cover windows, rather than being covered.
fn layer_is_above_windows(layer: wlr::Layer) -> bool {
    matches!(layer, wlr::Layer::Top | wlr::Layer::Overlay)
}

fn layer_holds_keyboard_focus(
    layer_focus: Option<wlr::LayerSurfaceId>,
    layers: &HashMap<wlr::LayerSurfaceId, LayerEntry>,
) -> bool {
    layer_focus.is_some_and(|id| layers.get(&id).is_some_and(|entry| entry.mapped))
}

/// The cursor for a pointer that has hold of `edges`, or could.
fn resize_cursor(edges: input::ResizeEdges) -> wlr::CursorShape {
    use wlr::CursorShape;
    match (edges.top, edges.bottom, edges.left, edges.right) {
        (true, _, true, _) => CursorShape::NwResize,
        (true, _, _, true) => CursorShape::NeResize,
        (_, true, true, _) => CursorShape::SwResize,
        (_, true, _, true) => CursorShape::SeResize,
        (true, ..) => CursorShape::NResize,
        (_, true, ..) => CursorShape::SResize,
        (_, _, true, _) => CursorShape::WResize,
        _ => CursorShape::EResize,
    }
}

/// Finding 6, testing: the client's `wlr::Edges` -> `input::ResizeEdges`
/// mapping [`State::begin_client_resize`] uses, extracted as a pure
/// field-by-field translation so it is unit-testable without a live
/// `wlr::Runtime` -- `begin_client_resize`'s own success path (a pointer
/// actually positioned over the window, `pointer_pressed` true) has no
/// headless-runtime way to inject a pointer position at all, so this
/// mapping is what stays testable of it.
fn resize_edges_from_wlr(edges: wlr::Edges) -> input::ResizeEdges {
    input::ResizeEdges {
        top: edges.top,
        bottom: edges.bottom,
        left: edges.left,
        right: edges.right,
    }
}

/// Translate the compositor library's modifier booleans into the model's
/// bitflags.
///
/// A free function taking four `bool`s rather than a method on
/// `wlr::Modifiers`, because that type belongs to another crate and this
/// mapping is the compositor's own decision -- and because a pure function is
/// the only part of the key path that can be unit-tested at all: a
/// `wlr::KeyEvent` cannot be constructed outside a live seat.
///
/// `logo` is the Super / Windows key, which is what this project's `SUPER`
/// binding token means (`registry-schema/src/lib.rs`).
pub fn to_model_modifiers(logo: bool, ctrl: bool, alt: bool, shift: bool) -> input::Modifiers {
    let mut out = input::Modifiers::empty();
    if logo {
        out |= input::Modifiers::SUPER;
    }
    if ctrl {
        out |= input::Modifiers::CTRL;
    }
    if alt {
        out |= input::Modifiers::ALT;
    }
    if shift {
        out |= input::Modifiers::SHIFT;
    }
    out
}

/// Whether an in-progress alt-tab session should end on this key event.
///
/// `watched` is the modifier flags [`input::modifiers_for_tokens`] derives
/// from the configured `cycle:alt_tab` binding -- not hardcoded to SUPER, so
/// a rebind (e.g. to ALT+Tab) still ends its session on the right key.
///
/// Two independent checks, not one, because neither alone is enough:
///
/// - `keysym_is_modifier(watched, keysym)` on a *release* (`!pressed`)
///   catches the modifier's own release **on that very event**. This is the
///   one that matters: wlroots' `keyboard_key_update` emits the `key` signal
///   *before* it calls `xkb_state_update_key`/`keyboard_modifier_update`
///   (`types/wlr_keyboard.c`), so `event.modifiers()` on the modifier key's
///   own release event still reports that modifier held -- `mods` cannot
///   see its own key going up. Only the keysym can.
/// - `!mods.contains(watched)` is the fallback for every event *after*
///   that one (or for any case the keysym check doesn't cover): once the
///   library's modifier state has actually updated, a session that somehow
///   missed its modifier's release event still ends on the very next key,
///   rather than lingering until an unrelated later sync.
///
/// A free function taking plain values rather than `&wlr::KeyEvent`, for the
/// same reason `to_model_modifiers` is one: `wlr::KeyEvent::new` is
/// `pub(crate)` to the `wlr` crate, so no test outside it can construct a
/// real one, and this is the only shape of the decision a test *can* drive.
pub fn alt_tab_should_end(
    watched: input::Modifiers,
    mods: input::Modifiers,
    pressed: bool,
    keysym: u32,
) -> bool {
    let modifier_released_this_event = !pressed && input::keysym_is_modifier(watched, keysym);
    modifier_released_this_event || !mods.contains(watched)
}

/// This compositor's `xdg-activation-v1` focus-steal policy, as a decision
/// over plain values so it can be table-tested: the decision needs a live
/// `State` and its toplevel map to reach otherwise, and neither is something
/// a unit test can stand up.
///
/// An activation may take the keyboard only when *all* of these hold:
///
/// - `requester == focused`: the token was requested by the window the user
///   is *currently* working in. This is the load-bearing condition -- the
///   one actually standing between a background process and the keyboard.
///   A window still holding focus is the only "a real user is interacting
///   with this client, right now" that this compositor can vouch for by
///   itself, and it makes the honored case exactly the intended one (the
///   app you are using handing you off to another of its windows).
/// - `target_activatable`: the target is mapped, not minimized, and on the
///   *active* workspace. A client's activation request never switches
///   workspaces or unminimizes here (owner ruling): honoring one that
///   cannot actually be focused where the user is looking would be a silent
///   no-op, so those cases take the refused path and raise an attention
///   hint the shell can show instead.
/// - `has_seat`: the client called `set_serial(serial, seat)` when minting
///   the token. **This is weaker than it looks and is not a security
///   check.** wlroots does *not* validate the serial against the seat: it
///   records whatever number the client passed, verbatim, and `has_seat`
///   only means "a seat was named at all". A token minted for another
///   process to redeem later usually lacks it, which is the whole of its
///   value here -- it filters out the sloppy case, not a determined one.
///   `requester == focused` is what carries the actual weight.
///
/// Everything else is refused -- not dropped: the caller marks the target
/// with an attention hint instead, so the shell can surface it without the
/// keyboard moving out from under the user.
fn activation_may_steal_focus(
    has_seat: bool,
    target_activatable: bool,
    requester: Option<WindowId>,
    focused: Option<WindowId>,
) -> bool {
    has_seat && target_activatable && requester.is_some() && requester == focused
}

/// Input passed to `State::handle_pointer`, in output logical coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerEvent {
    /// Button pressed while the pointer is over `id`.
    Press { id: WindowId, pointer: (i32, i32) },
    /// Pointer moved during an in-progress drag.
    Motion { pointer: (i32, i32) },
    /// Button released, ending an in-progress drag (a no-op if none is
    /// active).
    Release { pointer: (i32, i32) },
}

/// One mapped override-redirect (OR) X11 surface — an unmanaged pop-up (menu,
/// tooltip, combo/dropdown list, drag icon) tracked entirely outside the
/// `WindowManager` model (XWayland design Decision 4, M3).
///
/// An OR surface is never a `Window` row: it is placed at its own
/// client-requested coordinates, wears no server-side decoration, is not an
/// alt-tab or focus-MRU candidate, and stacks in the band **above** managed
/// toplevels. All the compositor keeps for it is where it goes and whether it
/// takes the keyboard; the scene node itself is the `wlr` crate's, built on
/// `associate` and reparented above `Band::Toplevel` on map.
#[derive(Debug, Clone, Copy)]
struct OverrideRedirectSurface {
    /// The pop-up's client-requested absolute geometry when it mapped, or as it was moved with
    /// its window since. `x`/`y` drive the scene-node placement; the size is
    /// kept so a later reposition can be re-clamped if needed.
    geometry: Rectangle,
}

/// One commit-family delivery, in arrival order. Recording the sequence (not
/// just the last of each kind in `last_commit`) is what makes a swapped
/// commit/precommit wiring fail: transposed callbacks still produce equal
/// masks, but never in this order with both timestamps set. Mirrors the
/// `wlr` crate's own `output_feedback.rs` harness shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitEvent {
    /// `OutputHandler::output_precommitted`: staged mask, not yet applied.
    Pre {
        fields: wlr::CommittedFields,
        when: std::time::Duration,
    },
    /// `OutputHandler::output_committed`: applied mask.
    Commit {
        fields: wlr::CommittedFields,
        when: std::time::Duration,
    },
}

/// One deferred test-harness probe stashed for the next live
/// `OutputHandler::frame` (see `State::pending_test_action`). One enum
/// rather than one `Option` stash field per probe: the arming sites and the
/// single `frame` dispatch arm all speak this one type.
enum TestAction {
    /// A scale `DbCommand::SetOutputScaleForTest` wants pushed onto the
    /// *live* `wlr::Output` (not just this model's `OutputSurface::scale`
    /// mirror): the target output id, the guarded scale, and the reply
    /// `frame` answers once the live output has actually adopted it -- not
    /// the `DbCommand` handler itself, since anything reading the *live*
    /// `wlr_output.scale` (the fractional-scale protocol's auto-sent
    /// `preferred_scale`, notably) needs the real thing.
    Scale(wlr::OutputId, f32, crossbeam_channel::Sender<bool>),
    /// A cursor move `DbCommand::MoveOutputCursorForTest` wants performed:
    /// the damage stimulus for the commit/damage round-trip test. Carries
    /// the target position plus the frame-kick count the command arm
    /// observed so the deferred report stays complete.
    CursorMove {
        x: f64,
        y: f64,
        kicked: usize,
        reply: crossbeam_channel::Sender<crate::dbus::DamageProbeReport>,
    },
    /// A `DbCommand::EmitRequestStateForTest` reply waiting for the next
    /// `frame` to emit one `request_state` signal on its live
    /// `&wlr::Output`: the request-state round-trip test's stimulus.
    /// Carries the frame-kick count the command arm observed, mirroring
    /// `CursorMove`, so the deferred report stays complete.
    RequestState {
        kicked: usize,
        reply: crossbeam_channel::Sender<crate::dbus::RequestStateProbeReport>,
    },
}

/// What a toplevel that has yet to map was told it will open as.
struct Opening {
    frame: icedtea_contract::Rectangle,
    app_id: String,
    fullscreen: bool,
}

/// What of a window decides where it is, as long as the pointer holds it.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Held {
    id: WindowId,
    geometry: Rectangle,
    workspace: u32,
    is_visible: bool,
    is_fullscreen: bool,
    is_maximized: bool,
    is_snapped: bool,
}

/// What a maximized or snapped window was before it was dragged off its place.
#[derive(Clone, Copy)]
struct Loosened {
    was: Held,
    floating: Option<Floating>,
}

/// How far the pointer has to go until a maximized or snapped window follows it.
const LOOSEN_AFTER: i32 = 8;

pub struct State {
    pub window_manager: WindowManager,
    pub config: Config,
    /// Outbound event channel. Every message carries the `seq` its mutation
    /// produced (review finding I2) so a subscriber can order signals
    /// against a `GetState()` snapshot and detect gaps.
    pub dbus_tx: crossbeam_channel::Sender<SeqEvent>,
    /// The compositor's Wayland side -- the one seam between this model and
    /// a client. See `wayland.rs`'s module doc.
    pub wayland: crate::wayland::Wayland,
    pub start_time: Instant,
    /// Wallpaper decode state (`render::spawn_wallpaper_decode` produces it;
    /// there is no renderer in this crate to upload or draw it yet).
    pub wallpaper: WallpaperState,
    /// The drag machine's current snap-preview target, in output logical
    /// coordinates, or `None` when no drag is in a snap-preview state. Set
    /// by the drag machine (Task 9); this is the geometry hook `render.rs`
    /// consumes.
    pub snap_preview: Option<icedtea_contract::Rectangle>,
    /// The scene rect node backing `snap_preview`, or `None` when no drag is
    /// showing one. Reconciled by `sync_snap_preview`, which must run
    /// immediately after every `snap_preview` assignment -- see that
    /// method's doc.
    snap_preview_rect: Option<wlr::RectId>,
    /// Output geometries keyed by output index. Used by fullscreen toggle.
    pub outputs: HashMap<u32, OutputSurface>,
    /// The next index `new_output` hands out. Monotonic, never reused --
    /// `outputs.len()` was tried first and is wrong the moment an output is
    /// removed and a new one added: `len()` computes the same index the
    /// removed output had, colliding with whatever the model (or a
    /// client-facing consumer) still remembers about it (review finding M2).
    next_output_index: u32,
    /// Incremented once per `LoopHandler::should_stop` call, i.e. once per
    /// event-loop turn regardless of what woke it (see that method's doc).
    /// Not read anywhere in a real boot -- this exists so a test can prove a
    /// negative ("the loop did not busy-spin") that no other observable
    /// state can: a wedged wake pipe (review finding C1) doesn't fail any
    /// assertion about *what* the loop did, only about how relentlessly it
    /// did nothing, and turn count is the only signal for that.
    pub turns: u64,
    /// Incremented once per `OutputHandler::frame` call. Review finding I1's
    /// test coverage: proves `new_output`'s `schedule_frame()` call actually
    /// results in at least one `frame` callback, not just that it compiles
    /// and doesn't panic.
    pub frames: u64,
    /// Where a fullscreen window is once it no longer is, keyed by window ID. It
    /// may be maximized or snapped there, and what changes that meanwhile
    /// changes this; see [`Self::place`].
    pub fullscreen_saved_geometry: HashMap<WindowId, icedtea_contract::Rectangle>,
    /// Where a window was when it last floated, for as long as it is maximized
    /// or snapped, in whatever order it became so. One that is neither has no
    /// entry, and one that has an entry and is not maximized is snapped. It is
    /// what every way back goes to: unmaximize, `snap:restore`, and a drag off
    /// its place, which keeps the size of it.
    pub floating: HashMap<WindowId, Floating>,
    /// The boxes of the outputs that are gone, until their windows are on others.
    gone_outputs: Vec<Rectangle>,
    /// The output that each window was on as they were last placed. Outputs that change one after
    /// the other lie over each other in between, and their boxes do not tell it then.
    window_outputs: HashMap<WindowId, u32>,
    /// Alt-tab cycling state, driven by `apply_action("cycle:alt_tab")` and
    /// ended by `end_alt_tab` (see its doc for the chosen end condition --
    /// driving this from a real keyboard filter is task 5's job).
    pub alt_tab: input::AltTabMachine,
    /// Pointer-driven window move/snap state machine.
    pub drag: input::DragMachine,
    /// Pointer-driven interactive-resize state machine, stepped by the same
    /// pointer motion/release path the drag machine uses. A client-driven
    /// resize request will start one again once task 5 wires the inbound
    /// half of that protocol back up.
    pub resize: input::ResizeMachine,
    /// The window that is dragged or resized, as it was taken hold of; see
    /// [`Self::end_stale_grab`].
    held: Option<Held>,
    /// Set by the drag that is under way, if it had to: see [`Self::loosen`].
    loosened: Option<Loosened>,
    /// Set by `apply_action("quit")`; the event loop (task 5 reintroduces
    /// one) checks this each iteration and calls `stop()` once true.
    pub quitting: bool,
    /// Set by `SeatHandler::session_lock_changed` while an
    /// `ext-session-lock-v1` client holds the session locked. The crate
    /// already refuses normal keyboard/pointer focus in this state (see
    /// `wlr::Runtime::is_session_locked`); this flag exists only so this
    /// model stops *fighting* that refusal -- without it, every geometry or
    /// focus mutation still queued behind the lock (a workspace switch, a
    /// close, a drag settling) would call `sync_window_to_scene`/
    /// `sync_seat_focus` and try to reassert toplevel keyboard focus the
    /// crate is silently dropping, which is at best wasted work and at
    /// worst a race the moment the lock is released. `session_lock_changed`
    /// clears it and restores focus to the MRU toplevel.
    pub session_locked: bool,
    /// What this compositor does itself about a lock: see [`crate::lock`].
    pub(crate) lock_screen: crate::lock::LockScreen,
    /// The name of the Wayland socket, for clients that outlive a compositor.
    pub(crate) socket: Option<String>,
    /// Last known pointer position in output logical coordinates. Task 5's
    /// input plumbing updates this on every pointer-motion event;
    /// button-only events (which carry no position of their own) read it
    /// back to build `PointerEvent::Press`/`Release`.
    pub pointer_location: (i32, i32),
    /// Whether a pointer button is currently held down. Maintained at the
    /// top of `SeatHandler::pointer_button`, before any routing, so
    /// `begin_client_move`/`begin_client_resize` can enforce the policy this
    /// crate substitutes for the seat/serial the library deliberately does
    /// not forward with `request_move`/`request_resize` (see `wlr::Toplevel
    /// Handler`'s doc on those methods): honor an interactive move/resize
    /// request only while a real button-down backs it, never on the
    /// client's claim alone.
    pub pointer_pressed: bool,
    /// Every button that is held.
    held_buttons: HashSet<u32>,
    /// The edges that the pointer is on, or that it has hold of. Its cursor says so.
    grip: Option<input::ResizeEdges>,
    /// It is over all that there is while the button is held that took an edge. No client gets to
    /// have the pointer, or the release of a press that it knows nothing of.
    grip_shield: Option<wlr::RectId>,
    /// What clients said of the size of their windows, without the title bar.
    size_limits: HashMap<WindowId, input::SizeLimits>,
    /// The edges by which a window was resized, and the frame that it got. Its client has not said
    /// yet what size it takes, and the other edges stay where they are for that. It holds only
    /// while the window has that frame.
    resized: HashMap<WindowId, (input::ResizeEdges, Rectangle)>,
    /// The modifier key that was pressed last, if it has an action of its own and nothing else
    /// happened since. See [`input::match_tap`].
    tapping: Option<u32>,
    /// Where the pointer last was, by its own events or as it was moved with its output. wlroots
    /// moves it by itself when the layout changes, before anything tells of that.
    pointer_at: Option<(f64, f64)>,
    /// M7: whether any touch point is currently down. Set by the touch
    /// notification handlers (`touch_down` sets, `touch_up` re-derives
    /// from `Runtime::touch_state`, `touch_cancelled` clears) and by the
    /// test-only `InjectTouch*` command arms the same way, and read by the
    /// `GetState` arm into `Snapshot.touch_active` (which the panel renders
    /// as its touch indicator). A model mirror rather than a live
    /// `touch_state()` read at `GetState` time so `GetState` stays a pure
    /// model read (see that arm's "no model mutation" comment).
    pub touch_active: bool,
    /// M7: whether the seat cursor currently shows an image. Refreshed on
    /// every pointer path (motion, button) from `Runtime::cursor_state`'s
    /// image when a runtime is attached (falling back to `true`: in
    /// production a motion always applies an image first), and on
    /// `new_output`. Read by the `GetState` arm into
    /// `Snapshot.cursor_visible`.
    pub cursor_visible: bool,
    /// M7: the cursor's last-known position in output-logical coordinates,
    /// or `None` before the first pointer motion. Updated wherever
    /// `pointer_location` is (every `pointer_motion`/`pointer_button`),
    /// but kept separate: `pointer_location` is the drag machine's live
    /// input (always some pair, `(0, 0)` at boot), while this is the
    /// shell-facing reading where "unknown yet" is expressible -- which is
    /// what `Snapshot.cursor_pos` carries.
    pub cursor_pos: Option<(i32, i32)>,
    /// The registry handle `reload_config_from_disk` / the `ReloadConfig`
    /// worker thread read from and `spawn_config_save` writes displays to.
    /// `None` (tests that never touch config I/O) makes both paths no-ops;
    /// production sets it from `lib.rs`'s boot `connect()`.
    pub registry: Option<Registry>,
    /// Directories scanned for `<app_id>.desktop` files by
    /// `handle_command`'s `SpawnApp` arm (the B1 launcher path). The
    /// compositor keeps its OWN index copy -- resolved at spawn time from
    /// these roots -- so no argv ever crosses D-Bus (see `apply_action`'s
    /// doc for the hardening rationale). They are the Start menu's
    /// ([`entry::app_dirs`], which says why they are trusted); tests point
    /// it at a temp dir via `set_app_dirs`.
    app_dirs: Vec<PathBuf>,
    /// Set by `set_config_reload_sender` once the caller has somewhere to
    /// send reload results (in production, `lib.rs`'s `run()`, which also
    /// keeps the paired receiver -- see `config_reload_rx`).
    /// `handle_command`'s `ReloadConfig` arm sends the freshly-loaded
    /// `Config` back over this from a worker thread so the redb I/O + JSON
    /// parse never blocks the caller's loop; `None` before that wiring
    /// exists is a no-op (nothing to reload into).
    config_reload_tx: Option<crossbeam_channel::Sender<Option<Config>>>,
    /// Paired receiving half of `config_reload_tx`, drained once per turn by
    /// `drain_config_reload`. `None` until `set_config_reload_receiver`
    /// wires it -- tests that only exercise the sender side (the reload
    /// tests below) never set this.
    config_reload_rx: Option<crossbeam_channel::Receiver<Option<Config>>>,
    /// Which model output index each library output id maps to.
    ///
    /// Kept because `OutputHandler::destroyed` is given only an id, and the
    /// model's geometry map is keyed by index.
    pub(crate) output_ids: HashMap<wlr::OutputId, u32>,
    /// The last commit observed per live output: the staged-field mask plus
    /// wlroots' commit timestamp, written by both
    /// `OutputHandler::output_committed` (applied) and
    /// `OutputHandler::output_precommitted` (staged, not yet applied) in
    /// emission order, so the surviving entry is the commit's view. Keyed by
    /// the always-unique [`wlr::OutputId`], like `output_ids`. Observation
    /// only -- the state is already applied (or, for precommit, staged) by
    /// the time either handler runs, so nothing here vetoes or recommits.
    /// `pub` so later wire-up tasks and integration tests can read it; the
    /// commit handlers only ever `insert`, while `destroyed` prunes the dead
    /// id alongside `output_ids` so the map keeps covering exactly the live
    /// set instead of leaking one entry per unplugged output.
    pub last_commit: HashMap<wlr::OutputId, (wlr::CommittedFields, std::time::Duration)>,
    /// The last damage extents observed per live output: the smallest box
    /// containing every rectangle of the region
    /// `OutputHandler::output_damaged` was given, via `Region::extents`.
    /// Written in emission order, so the surviving entry is the latest
    /// damage's view. Keyed by the always-unique [`wlr::OutputId`], like
    /// `output_ids`. Observation only -- damage recorded here never touches
    /// the render loop (the frame callback commits the scene on its own
    /// schedule). `pub` so later wire-up tasks and integration tests can
    /// read it; the damage handler only ever `insert`s, while `destroyed`
    /// prunes the dead id alongside `output_ids` so the map keeps covering
    /// exactly the live set instead of leaking one entry per unplugged
    /// output.
    pub last_damage: HashMap<wlr::OutputId, wlr::Box2D>,
    /// Every damage delivery in arrival order: `(output id, extents)`
    /// pushed by `OutputHandler::output_damaged` alongside the
    /// `last_damage` insert. `last_damage` keeps only the surviving entry
    /// per output, which can never show which output damaged last -- this
    /// log can, which is its only reason to exist (the last-writer guard
    /// for the commit/damage round-trip tests: it pins the damage that
    /// actually arrived most recently). Observation only, same
    /// dispatch-path rules as the maps (record, never panic). Capped at
    /// the newest [`COMMIT_LOG_CAP`] entries, like `commit_log`;
    /// `destroyed` prunes the dead id alongside the maps. `pub` so
    /// integration tests can assert the order after a run.
    pub damage_log: Vec<(wlr::OutputId, wlr::Box2D)>,
    /// Every commit-family delivery in arrival order: `(output id, event)`
    /// pushed by `OutputHandler::output_precommitted` (`Pre`: staged, not yet
    /// applied) and `OutputHandler::output_committed` (`Commit`: applied).
    /// `last_commit` keeps only the surviving entry per output, which can
    /// never show that precommit preceded commit -- this log can, which is
    /// its only reason to exist (task 7 wire-up proof). Observation only,
    /// same dispatch-path rules as the maps (record, never panic). Capped at
    /// the newest [`COMMIT_LOG_CAP`] entries so a long session cannot grow
    /// it without bound; `destroyed` prunes the dead id alongside the maps. `pub` so
    /// integration tests can assert the order after a run.
    pub commit_log: Vec<(wlr::OutputId, CommitEvent)>,
    /// The last client-requested output state per live output: the
    /// field mask `OutputHandler::output_state_requested` was given (the
    /// output-management protocol's ask, not what was applied). Mask only
    /// -- a literal apply from a mask is impossible; the full apply lives
    /// in `output_configuration_applied`. Same insert-only handler plus
    /// `destroyed`-prunes shape as `last_commit`/`last_damage`.
    pub last_request: HashMap<wlr::OutputId, wlr::CommittedFields>,
    /// One deferred test-harness probe awaiting the next live
    /// `OutputHandler::frame` -- the only place after boot this crate has a
    /// live `&wlr::Output` to act on (there is no `Runtime` method that
    /// reaches an output by id outside a handler callback). Single-shot by
    /// design: arming while one is outstanding overwrites it (with a warn),
    /// and `frame` takes it before acting so a rejection still consumes the
    /// entry rather than retrying forever. `None` almost all the time.
    pending_test_action: Option<TestAction>,
    /// The outputs that are off, each with why. They have no entry in
    /// `self.outputs` / `self.output_ids`: every output is in one or the other,
    /// but for one without a renderer.
    ///
    /// Keyed by the always-unique [`wlr::OutputId`] and not by name: two unnamed
    /// ones would be one (review finding #15). The name is for
    /// `output_configuration_applied`, which is handed no id. `destroyed` prunes
    /// this.
    pub(crate) off_outputs: HashMap<wlr::OutputId, OffOutput>,
    /// Where the outputs are to each other, on and off.
    arrangement: Arrangement,
    /// What clients have asked for before the saved displays were read, if it says where any is to
    /// be. That is applied to those once they are, in order: each is about the outputs that were
    /// on then.
    asked_unread: Vec<Vec<Asked>>,
    /// See [`Self::settle_stand_in`]: the outputs that the user disabled and that are
    /// on all the same, as there is no other or as they could not be switched off.
    stand_in: Vec<wlr::OutputId>,
    /// Whether outputs came or went since that was looked at.
    outputs_changed: bool,
    /// Whether an output has another size, for which wlroots may have moved others, since that
    /// was last looked at. See [`State::follow_moved_outputs`].
    outputs_moved: bool,
    /// When to try again to light an output, if none is on and none could be lit, or to
    /// switch off one that is not to be on, and how long that was waited for.
    relight: Option<(std::time::Instant, std::time::Duration)>,
    /// The outputs that got another mode or transform in this turn of the loop.
    /// wlroots drops from a commit what is so already.
    reshaped: Vec<wlr::OutputId>,
    /// Whether the saved displays are known. Until then `config.displays` has only
    /// what was changed since the start, and none of it is saved.
    pub(crate) displays_loaded: bool,
    /// The displays that were changed here, each with the number of the save that has it last.
    /// They are as in `config.displays`, whatever is read of them, until a read begins when
    /// the registry is known to have that save: see [`Self::forget_saved_displays`].
    changed_displays: HashMap<String, u64>,
    /// How many saves `display_saver` was sent, and which of those the registry has of each
    /// display.
    display_saves: (u64, StoredDisplays),
    /// The worker that writes displays, once one was changed: see
    /// [`Self::spawn_config_save`].
    display_saver: Option<crossbeam_channel::Sender<Vec<icedtea_registry_schema::DisplayConfig>>>,
    /// Whether a worker loads the settings, and if so, whether they were asked for again since:
    /// there is one at a time, or what an older one has read could come last.
    loading: Option<bool>,
    /// Whether [`Self::light_output`] is to fail, which it does for no headless
    /// output by itself.
    #[doc(hidden)]
    pub cannot_light_for_test: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Whether [`Self::disable_output`] is to fail.
    cannot_disable_for_test: bool,
    /// The name of an output that gets no frame, as one whose commits all fail.
    #[doc(hidden)]
    pub stuck_output_for_test: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    /// What a test does from inside the loop: there are no outputs outside of it.
    #[cfg(test)]
    in_loop: Option<InLoop>,
    /// The scene rect painted behind everything, once boot has made one.
    background: Option<wlr::RectId>,
    /// The fd source SIGINT/SIGTERM write to. Compared in `fd_ready` so that
    /// a future second source cannot be mistaken for this one.
    shutdown_source: Option<wlr::SourceId>,
    /// The D-Bus service's command channel, drained once per loop turn (by
    /// `fd_ready`'s `cmd_wake_source` arm, and as a backstop by
    /// `should_stop`).
    cmd_rx: Option<crossbeam_channel::Receiver<crate::dbus::DbCommand>>,
    /// The fd source `CompositorInterface::send` (`dbus.rs`) nudges after every
    /// command it forwards onto `cmd_rx`. Compared in `fd_ready` the same
    /// way `shutdown_source` is; without it a command sent while the loop is
    /// blocked in `dispatch(-1)` would sit undrained until some unrelated
    /// event happened to wake the loop anyway.
    cmd_wake_source: Option<wlr::SourceId>,
    /// The fd source `spawn_config_reload`'s worker thread nudges after
    /// sending a freshly-loaded config over `config_reload_tx`. Same
    /// purpose as `cmd_wake_source`, for `drain_config_reload`.
    config_reload_wake_source: Option<wlr::SourceId>,
    /// Write half of the pipe registered as `config_reload_wake_source`.
    /// Kept here (not just handed to the one worker thread that exists when
    /// `set_config_reload_wake` runs) because `spawn_config_reload` can spin
    /// up a fresh worker on every reload trigger, and each one needs its own
    /// `try_clone`d handle -- see that method's doc.
    config_reload_wake: Option<std::os::unix::net::UnixStream>,
    /// The receiving half of `render::spawn_wallpaper_decode`'s channel,
    /// drained once per turn by `drain_wallpaper` (mirrors `config_reload_rx`
    /// for the wallpaper decode worker). `None` until `set_wallpaper_receiver`
    /// wires it -- boot is the only caller, since there is exactly one decode
    /// worker per process lifetime.
    wallpaper_rx: Option<crossbeam_channel::Receiver<Option<image::RgbaImage>>>,
    /// Whether `drain_wallpaper` has ever successfully received a result on
    /// `wallpaper_rx`. Distinguishes the two ways the channel can report
    /// `Disconnected`: before this is `true`, disconnect-without-a-message
    /// means the worker really did exit early (panicked) and is worth a
    /// warn; after it, the worker sent its one message and exited exactly as
    /// designed, and the sender dropping is the expected, silent end of its
    /// lifetime (review finding M4).
    wallpaper_received: bool,
    /// The fd source the wallpaper decode worker nudges after it sends its
    /// result. Compared in `fd_ready` the same way `config_reload_wake_source`
    /// is, so a result produced while the loop is idle in `Until::Stop`'s
    /// blocking `dispatch(-1)` is picked up immediately rather than sitting
    /// unseen until an unrelated event happens to wake the loop.
    wallpaper_wake_source: Option<wlr::SourceId>,
    /// Write half of the pipe registered as `wallpaper_wake_source`, kept
    /// alive here for the same reason `config_reload_wake` is (review
    /// finding C1, fixed the same way `shutdown_source`'s sibling comment
    /// and `spawn_config_reload` both already document): the wallpaper
    /// decode worker is only ever handed a `try_clone`d copy, never this
    /// original. Without an owner that outlives the worker thread, the
    /// worker's clone was the *only* live write half, and it dropped the
    /// moment the thread exited after its one send -- leaving the
    /// registered read end with a permanent `EPOLLHUP` on libwayland's
    /// level-triggered loop, so `fd_ready`'s wallpaper arm (and
    /// `drain_wallpaper`'s "likely panicked" warn, before the M4 fix above)
    /// fired every single turn forever, for the rest of the process's life.
    wallpaper_wake: Option<std::os::unix::net::UnixStream>,
    /// One buffer scene node per output currently showing the decoded
    /// wallpaper image, keyed by the same model output index `outputs` is.
    /// Empty whenever `wallpaper.decoded()` is `None` (pre-decode, or a
    /// decode that failed) -- `sync_wallpaper_nodes` tears every node down
    /// in that case, leaving the solid `background` rect (`lib.rs::run()`)
    /// as the only thing on screen. `pub(crate)` so `wallpaper_node_count`
    /// can read it for test introspection without exposing the map itself.
    wallpaper_nodes: HashMap<u32, wlr::BufferId>,
    /// Font enumeration and glyph raster caches for `text::rasterize_title`.
    ///
    /// Deviation 5: built lazily, once, and never rebuilt.
    /// `FontSystem::new` walks every font directory on the machine (tens of
    /// milliseconds), and `SwashCache` is pure memoization of glyph rasters,
    /// so both belong to the process rather than to a call. A `OnceCell`
    /// rather than an eager field because the overwhelming majority of this
    /// crate's `State`s -- every unit test -- never rasterize anything at
    /// all, and must not pay for a font scan to construct a model.
    pub(crate) fonts: std::cell::OnceCell<(cosmic_text::FontSystem, cosmic_text::SwashCache)>,
    /// Per-window memo of the last title raster: the inputs it was made
    /// from, the pixels that came out, and the generation that names them.
    ///
    /// `sync_window_to_scene` runs on every geometry mutation -- once per
    /// pointer motion during a drag -- while a title's *pixels* only change
    /// when the text, the width available for it, or the resolved text color
    /// changes. This memo is what keeps an unchanged title from being
    /// re-shaped on every one of those syncs; the `generation` is what keeps
    /// it from being re-*uploaded* (review finding M2), which is the more
    /// expensive half: the seam remembers which generation each title node
    /// currently holds and skips `update_buffer` -- and the scene damage
    /// that comes with it -- when it already matches. The pixels are
    /// borrowed across the seam rather than cloned, so a cache hit costs a
    /// map lookup and nothing else.
    ///
    /// `None` on the pixel side is a *cached negative*: this title
    /// rasterized to nothing (empty, or unshapeable on this machine) and
    /// must not be retried on every sync. Dropped in `forget_window` and in
    /// the two teardown paths that bypass it (`apply_config`, and
    /// `sync_window_to_scene`'s vanished-row arm), so a window's raster
    /// never outlives it.
    title_rasters: HashMap<WindowId, TitleRasterEntry>,
    /// Source of `TitleRasterEntry::generation`. Monotonic and never reused,
    /// so "the seam holds generation N" can only ever mean one exact set of
    /// pixels -- across windows as well as within one.
    next_title_generation: u64,
    /// Decoration preferences stated by clients that have no model window
    /// yet, in `Window::client_decorations_requested`'s own three-valued
    /// spelling.
    ///
    /// A client creates its `zxdg_toplevel_decoration_v1` and calls
    /// `set_mode` on it *before* its initial commit, which is well before
    /// `mapped` creates the model row -- so the preference arrives with
    /// nowhere to put it. Parking it here and applying it at `new_toplevel`
    /// is what keeps an explicit "I draw my own decorations" from being
    /// silently dropped and the window handed a band it asked not to have.
    /// Entries are removed when the toplevel is bound (`new_toplevel`) or
    /// dies unmapped (`forget_toplevel`), so this never outgrows the set of
    /// unmapped toplevels.
    pending_decorations: HashMap<crate::wayland::ToplevelKey, Option<bool>>,
    /// The toplevels between their initial commit and their mapping, with what
    /// each was last told: the only unmapped ones that may be sent a configure.
    opening: HashMap<crate::wayland::ToplevelKey, Opening>,
    /// Every live wlr-layer-shell surface's model-side bookkeeping, keyed
    /// by the library's own id. Populated at `new_layer_surface`, kept
    /// current on every `layer_surface_commit`, and removed only at
    /// `layer_surface_destroyed` -- an unmap leaves the entry in place
    /// (see `layer_surface_unmapped`'s doc, mirroring the toplevel
    /// unmapped/mapped distinction `Window::mapped` already draws).
    pub layers: HashMap<wlr::LayerSurfaceId, LayerEntry>,
    /// The name of the output that a surface was on before it went to another one because that
    /// was gone. It goes back there.
    layer_homes: HashMap<wlr::LayerSurfaceId, String>,
    /// The bars that are out of sight under a fullscreen window
    /// ([`State::sync_hidden_bars`]).
    hidden_bars: HashSet<wlr::LayerSurfaceId>,
    /// The keyboard-interactive layer surface currently holding seat
    /// keyboard focus, if any. Tracked separately from the model's own
    /// window focus because a layer surface has no `WindowId` at all --
    /// this is what `layer_surface_unmapped`/`layer_surface_destroyed`
    /// check before calling `sync_seat_focus` to hand focus back to
    /// whatever the model says is focused.
    layer_focus: Option<wlr::LayerSurfaceId>,
    /// The active keyboard shortcuts inhibitors, each with what had the keyboard when it came:
    /// see [`Self::keyboard_root`].
    inhibitors: HashMap<wlr::ShortcutsInhibitorId, Option<PopupRoot>>,
    /// Whether the clients were told that the shortcuts are held back.
    told_inhibited: bool,
    /// How the settings app records a shortcut, or did, see [`Self::tell_of_inhibitors`]; and
    /// when the loop wakes for that at the latest.
    recording: Option<Recording>,
    recording_wake: Option<std::time::Instant>,
    /// The last thing the user did was to press the shortcut that ends the session, and
    /// [`Self::keeps_quit`] had the settings app get it.
    quit_was_kept: bool,
    /// Source of [`LayerEntry::sequence`]. Monotonic and never reused, the
    /// same shape as `next_title_generation`.
    next_layer_sequence: u64,
    /// Every live popup's model-side bookkeeping, keyed by the library's own
    /// id. Populated at `new_popup`, kept current on map/unmap/reposition,
    /// removed at `popup_destroyed` -- and pruned wholesale when a chain's
    /// root dies, since a root's death takes its popups with it and the
    /// per-popup destroys may never be delivered.
    popups: HashMap<crate::wayland::PopupKey, PopupEntry>,
    /// Creation-ordered; the tail is the topmost popup.
    ///
    /// Z-order itself is the scene's (contract §2.2: a popup's scene subtree
    /// hangs off its parent's, so it stacks with its parent for free and the
    /// compositor never calls `wlr_scene_node_place_*` for a popup). This
    /// exists for the two things the scene cannot answer from the model side:
    /// hit-testing (`popup_at_point`) and dismissal order.
    ///
    popup_stack: Vec<crate::wayland::PopupKey>,
    /// How many popups this compositor has itself closed through
    /// `Wayland::dismiss_popup` since boot, summed over every call.
    ///
    /// Introspection for `compositor/tests/popups.rs`, which cannot see this
    /// number any other way: the client-visible `popup_done` order is
    /// wlroots' (it frees a popup's children before the popup), so the count
    /// is the only place a shallow-first dismissal shows up -- it finds the
    /// deeper rows already swept and under-counts. Read through
    /// `DbCommand::PopupsDismissed`.
    popups_dismissed: usize,
    /// Source of [`PopupEntry::sequence`]. Monotonic and never reused, the
    /// same shape as `next_layer_sequence`.
    ///
    next_popup_sequence: u64,
    /// Whom keyboard focus returns to when a **grabbing** chain ends.
    ///
    /// Set only when a chain's first popup grabs (contract deviation D3: a
    /// non-grabbing popup never moves focus, so restoring one would be the
    /// move rule 2 forbids). Taken -- not merely read -- by
    /// `restore_focus_after_popups`, so a second chain cannot inherit the
    /// first one's target.
    ///
    focus_before_popup: Option<PopupRoot>,
    /// What [`Self::model_focus`] was when `focus_before_popup` was parked, or
    /// after the last click since.
    focus_at_popup: (Option<WindowId>, Option<wlr::LayerSurfaceId>),
    /// [`Self::sync_seat_focus`] could do nothing, for a grab. It is to be
    /// called again when that is over.
    seat_sync_owed: bool,
    /// Rasterized button symbols. Unlike `title_rasters` this needs no
    /// per-window entry: the pixels are a pure function of the key, so it
    /// holds one entry per symbol and text color, shared by every window.
    /// A palette change empties it.
    button_glyph_cache: HashMap<ButtonGlyphKey, ButtonGlyphEntry>,
    /// The icon theme behind the title bars' icons, and the worker that reads
    /// it. A palette change makes it read the theme again.
    title_icons: crate::icons::TitleIcons,
    /// The fd source the worker nudges after each answer; its write half is
    /// `title_icons`'.
    icon_wake_source: Option<wlr::SourceId>,
    /// The title-bar button, if any, the pointer currently sits over --
    /// `(window, button index)`, `decoration::button_at`'s own index order.
    /// Recomputed on every pointer motion (`update_ssd_hover`); scene-only
    /// state, so changing it re-syncs the affected window(s)'s decoration
    /// but never emits a `contract::Event` -- there is no model mutation
    /// here, only a color the seam draws.
    ssd_hover: Option<(WindowId, usize)>,
    /// The title-bar button, if any, currently held down -- set for the
    /// span of `handle_pointer_press`'s own button-action branch, so the
    /// pressed color is what that press's `sync_window_to_scene` call sees
    /// before the action it triggers (close/maximize/minimize) runs. Same
    /// "scene-only, no `Event`" rule as `ssd_hover`.
    ssd_press: Option<(WindowId, usize)>,
    /// Which model window each mapped **managed** X11 (Xwayland) surface backs.
    ///
    /// The M1 spike's minimal parallel binding: xdg toplevels ride
    /// `wayland::Wayland`'s `ToplevelKey`↔`WindowId` maps and the
    /// `ToplevelId`-keyed scene seam, but an `XwaylandSurfaceId` has no
    /// `ToplevelId`, so a managed X11 window enters the same `WindowManager`
    /// model through this side-table instead of that seam. It proves one X11
    /// window reaches the model end-to-end; the fuller `SurfaceKey`
    /// generalization that folds both onto one focus/stacking/SSD path is a
    /// later milestone (M2). Override-redirect surfaces are never entered here.
    xwayland_windows: HashMap<wlr::XwaylandSurfaceId, WindowId>,
    /// Every mapped override-redirect (OR) X11 surface, keyed by
    /// `XwaylandSurfaceId` — the M3 unmanaged-pop-up side-table (XWayland design
    /// Decision 4). Deliberately **not** the `WindowManager` model: an OR
    /// surface is a menu/tooltip/combo popup positioned at its own coordinates,
    /// above managed toplevels, with no SSD and no place in alt-tab/MRU. Entries
    /// are added on `xwayland_surface_mapped` (and on a managed→OR runtime flip),
    /// repositioned on `request_configure`, and removed on unmap/destroy (or on
    /// an OR→managed flip). Native xdg-popups are modelled separately, by
    /// `State::popups`/`PopupEntry`: they hang off a `PopupHost`, are placed
    /// against `popup_constraint_box`, and never enter `WindowManager` either.
    override_redirect: HashMap<wlr::XwaylandSurfaceId, OverrideRedirectSurface>,
    /// The stack of focus-taking OR pop-ups that hold the seat keyboard, oldest
    /// first — the override-redirect analogue of [`layer_focus`](Self::layer_focus),
    /// but a stack rather than a single slot so nested menus nest correctly
    /// (review finding #7).
    ///
    /// A focus-taking OR pop-up (a keyboard-navigable menu) is handed the
    /// keyboard on map and pushed here; a submenu that opens over it is pushed on
    /// top. While the stack is non-empty, `sync_seat_focus` must not reassert the
    /// model's toplevel focus over the top entry (exactly the churn `layer_focus`
    /// guards against). When the top pop-up unmaps, is destroyed, or flips back
    /// to managed, it is popped and the keyboard returns to the *parent* menu
    /// still beneath it — only when the stack empties does the model's toplevel
    /// focus come back. A middle entry closing is simply spliced out, leaving the
    /// current holder untouched.
    or_keyboard_stack: Vec<wlr::XwaylandSurfaceId>,

    /// Whether `layer_focus` got the keyboard after the top of
    /// `or_keyboard_stack`, when there are both: it is the last one's.
    layer_over_menus: bool,
    /// An X11 menu with the keyboard that turned into this window, which has
    /// the keyboard over the menus beneath while it is focused.
    window_over_menus: Option<WindowId>,
    /// The `DISPLAY` name (`:N`) Xwayland last advertised, captured on
    /// `xwayland_ready`. `None` until Xwayland is up (or on a build/host with no
    /// Xwayland at all). Read back by the test-only `DbCommand::XwaylandDisplay`
    /// accessor, and the value exported into the environment session children
    /// inherit.
    xwayland_display: Option<String>,
    /// Scene nodes of currently-placed input-method candidate popups, keyed by
    /// the crate's [`wlr::InputPopupSurfaceId`]. Written in
    /// `SeatHandler::new_popup_surface` (the node `add_input_popup_in_band`
    /// returned) and removed in `popup_surface_destroyed`. The crate exposes no
    /// by-id popup-position accessor, so the compositor keeps this so the
    /// test-only `DbCommand::InputPopupPosition` oracle can resolve a placed
    /// popup's scene position through `wlr::Runtime::node_position`.
    input_popup_nodes: HashMap<wlr::InputPopupSurfaceId, wlr::NodeId>,
    /// The live preedit overlay, if composing text is currently shown. A
    /// dedicated field — not `input_popup_nodes`, whose lifecycle is the
    /// candidate popup's — written by the IME-commit hook and cleared by
    /// every hide path (commit-string, deactivate, keyboard-focus change).
    /// Read back by the test-only `DbCommand::PreeditOverlay` oracle.
    preedit_overlay: Option<crate::ime_overlay::PreeditOverlay>,
}

/// What a cached title raster depends on: the title text, the pixel width
/// available for it, and the *resolved* foreground color. Anything else
/// changing -- position, height, workspace -- cannot change the pixels.
///
/// The color rather than a `focused` flag (review finding M3): focus is
/// only one of the two things that pick the text color, the palette being
/// the other. Keying on the resolved bytes covers both, and covers them
/// exactly -- a reload that changed some unrelated part of the config
/// re-uses the raster, while one that changed `palette.foreground`
/// invalidates it even if the reload someday stops destroying every window.
///
/// The app icon is drawn into the same raster, so it is part of the key.
type TitleRasterKey = (String, crate::icons::Shown, i32, [u8; 4]);

/// A rasterized title's pixels: `(width, height, premultiplied RGBA)`.
type TitlePixels = (i32, i32, Vec<u8>);

/// What a cached button raster depends on: the symbol's icon name, the cell
/// it was drawn into, and the text color -- see `button_glyph_cache`'s own
/// doc for why there is no per-window component.
type ButtonGlyphKey = (&'static str, i32, i32, [u8; 4]);

/// One button symbol's memoized raster; the fields are `TitleRasterEntry`'s.
struct ButtonGlyphEntry {
    /// Which icon it shows ([`crate::icons::Shown::serial`]); `None` is the
    /// font's glyph.
    icon: Option<u64>,
    generation: u64,
    pixels: Option<Vec<u8>>,
}

/// One window's memoized title raster.
struct TitleRasterEntry {
    /// The inputs these pixels were shaped from; a miss against this is the
    /// only thing that shapes.
    key: TitleRasterKey,
    /// Names this exact set of pixels for the seam's upload check. Bumped
    /// only when the pixels are re-shaped.
    generation: u64,
    /// `None` is a cached negative -- nothing shaped, show the bare band.
    pixels: Option<TitlePixels>,
}

/// Left inset of the title text inside the band, in pixels.
const TITLE_PAD_X: i32 = 8;

/// The cell of a title bar's buttons that each symbol is rasterized into. All
/// three rects share one size (`BUTTON_WIDTH x TITLE_BAR_HEIGHT`).
fn button_cell(bar: Rectangle) -> (i32, i32) {
    let cell = crate::decoration::button_rects(bar)[0];
    (cell.width.max(1), cell.height.max(1))
}

/// The button symbols' icon names, `decoration::button_rects`' own order;
/// for a maximized window the middle one restores.
fn button_icons(maximized: bool) -> [&'static str; 3] {
    let middle = if maximized {
        "window-restore-symbolic"
    } else {
        "window-maximize-symbolic"
    };
    ["window-minimize-symbolic", middle, "window-close-symbolic"]
}

/// What each button shows when the icon theme has no symbol for it: an
/// en-dash for minimize, a hollow square for maximize and a
/// multiplication-x for close. Plain Unicode, so `cosmic-text`'s ordinary
/// font fallback draws them on a machine with no icon theme at all.
const BUTTON_GLYPHS: [&str; 3] = ["\u{2013}", "\u{25A1}", "\u{2715}"];

/// `color` at `alpha`, premultiplied -- every channel scaled, not just the
/// alpha one, because the wlroots scene graph composites premultiplied
/// colors and a rect whose RGB outran its alpha would come out brighter than
/// the same color opaque.
fn premultiply(color: [f32; 4], alpha: f32) -> [f32; 4] {
    let a = (color[3] * alpha).clamp(0.0, 1.0);
    [color[0] * a, color[1] * a, color[2] * a, a]
}

/// How well `color` shows on an opaque `background`
/// ([`icedtea_icons::Rgba::contrast_on`]).
fn contrast(color: [u8; 4], background: [f32; 4]) -> f32 {
    let [r, g, b, a] = color.map(|channel| f32::from(channel) / 255.0);
    let [on_r, on_g, on_b, _] = background;
    let behind = icedtea_icons::Rgba {
        r: on_r,
        g: on_g,
        b: on_b,
        a: 1.0,
    };
    icedtea_icons::Rgba { r, g, b, a }.contrast_on(behind)
}

/// The first of `wanted` that has [`icedtea_icons::GRAPHIC_CONTRAST`] on
/// `background`, or else black or white: one of them has at least 4.5 on any
/// color there is.
fn legible_on(background: [f32; 4], wanted: [[u8; 4]; 2]) -> [u8; 4] {
    let shows = |color: &[u8; 4]| contrast(*color, background) >= icedtea_icons::GRAPHIC_CONTRAST;
    wanted.into_iter().find(shows).unwrap_or_else(|| {
        let [black, white] = [[0, 0, 0, 255], [255; 4]];
        if contrast(black, background) > contrast(white, background) {
            black
        } else {
            white
        }
    })
}

/// Whether an action may run while the session is locked: by what it does, not by
/// the key that it is bound to. Whoever presses that need not be the user.
///
/// These neither open a window, nor show or read any content, nor lose any work.
/// Some programs can do nothing else. The others are known by the first of their
/// arguments that is not an option, which says what they do. Whatever else there
/// is, a script that sets the volume included, is not known to be safe, and does
/// not run. Nor does `icedtea-session poweroff|reboot|logout`, which ends every app.
/// An option that is not listed here may take what follows for its value, so it is
/// not known to be safe either.
fn is_safe_while_locked(action: &str) -> bool {
    /// They set the volume or the brightness, whatever they are told.
    const SAFE: [&str; 4] = ["amixer", "pamixer", "brightnessctl", "light"];
    /// Each with its options that take a value, those that take none, and what it
    /// may do.
    type SafeTo = (
        &'static str,
        &'static [&'static str],
        &'static [&'static str],
        &'static [&'static str],
    );
    const SAFE_TO: [SafeTo; 4] = [
        (
            "icedtea-session",
            &[],
            &[],
            &["lock", "suspend", "hibernate"],
        ),
        ("wpctl", &[], &[], &["set-volume", "set-mute"]),
        (
            "pactl",
            &["-s", "--server", "-n", "--client-name"],
            &[],
            &[
                "set-sink-volume",
                "set-sink-mute",
                "set-source-volume",
                "set-source-mute",
            ],
        ),
        (
            "playerctl",
            &["-p", "--player", "-i", "--ignore-player"],
            &["-a", "--all-players", "-s", "--no-messages"],
            &["play", "pause", "play-pause", "stop", "next", "previous"],
        ),
    ];
    let Some((program, args)) = action.strip_prefix("spawn:").and_then(parse_spawn_argv) else {
        return false;
    };
    if SAFE.contains(&program.as_str()) {
        return true;
    }
    SAFE_TO.iter().any(|(safe, with_value, flags, verbs)| {
        let mut args = args.iter().map(String::as_str);
        let verb = loop {
            match args.next() {
                Some(option) if with_value.contains(&option) => {
                    args.next();
                }
                Some(option) if flags.contains(&option) => {}
                Some(option) if option.starts_with("--") && option.contains('=') => {}
                // Any other option is no verb either.
                verb => break verb,
            }
        };
        *safe == program && verb.is_some_and(|verb| verbs.contains(&verb))
    })
}

/// Run `program` on its own.
///
/// `wait` must run for every child or it stays a zombie, and not on the main loop,
/// which a long-lived app would stall.
fn spawn_reaped(program: &str, args: &[String]) -> std::io::Result<()> {
    let mut child = std::process::Command::new(program).args(args).spawn()?;
    let reaper = std::thread::Builder::new()
        .name("spawn-reaper".to_string())
        .spawn(move || {
            let _ = child.wait();
        });
    if let Err(err) = reaper {
        tracing::warn!(%err, program, "nobody waits for its end");
    }
    Ok(())
}

/// Field codes stripped from an `Exec` value before spawn: the freedesktop
/// `%f %F %u %U %d %D %n %N %i %c %k %v %m` placeholders carry file/URL/icon
/// arguments the v1 launcher never supplies, so exec'ing them literally
/// would hand every launched app a garbage argv (a literal `%f`). Mirrors
/// `shell::launcher::DesktopEntry::display_exec`'s strip rule -- same
/// single-scan order (strip first, unescape `%%` after, so `"%%f"` reads as
/// an escaped percent plus `f`, not a field code) so both sides agree on
/// what runs versus what is shown. Any other `%x` sequence and a lone `%`
/// stay verbatim. No whitespace collapsing here (unlike the display form):
/// the result feeds `parse_spawn_argv` directly, and collapsing would
/// corrupt quoted multi-space arguments.
fn strip_exec_field_codes(raw: &str) -> String {
    // Placeholder for an escaped percent: strip first, unescape after, in a
    // single scan so `"%%f"` cannot collapse into a field code.
    const ESCAPED: char = '\u{E000}';
    const CODES: &[char] = &[
        'f', 'F', 'u', 'U', 'd', 'D', 'n', 'N', 'i', 'c', 'k', 'v', 'm',
    ];
    let mut stripped = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' {
            stripped.push(c);
            continue;
        }
        match chars.peek() {
            Some('%') => {
                chars.next();
                stripped.push(ESCAPED);
            }
            Some(next) if CODES.contains(next) => {
                chars.next();
            }
            _ => stripped.push('%'),
        }
    }
    stripped.replace(ESCAPED, "%")
}

/// What launching one `.desktop` entry takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchEntry {
    /// The `Exec` value.
    pub exec: String,
    /// Whether the program runs in a terminal (`Terminal=true`).
    pub terminal: bool,
}

/// How long after a failed save the displays are saved again.
const SAVE_AGAIN: std::time::Duration = std::time::Duration::from_secs(10);

/// The number of the last save of each display that the registry has.
type StoredDisplays = std::sync::Arc<std::sync::Mutex<HashMap<String, u64>>>;

/// Have `save` write each of the `changes`, in their order, until the compositor is gone.
/// What it does not take, as while the daemon is restarted, is written with the next one,
/// or `again` later. It returns the paths that it left alone, as they cannot be read: these are
/// not `stored`.
fn save_displays(
    changes: &crossbeam_channel::Receiver<Vec<icedtea_registry_schema::DisplayConfig>>,
    mut save: impl FnMut(
        &[icedtea_registry_schema::DisplayConfig],
    ) -> Result<Vec<String>, icedtea_registry::RegistryError>,
    again: std::time::Duration,
    stored: &StoredDisplays,
) {
    use crossbeam_channel::RecvTimeoutError;
    let mut received = 0;
    let mut unsaved: Vec<icedtea_registry_schema::DisplayConfig> = Vec::new();
    loop {
        let changed = match unsaved.is_empty() {
            true => changes.recv().map_err(|_| RecvTimeoutError::Disconnected),
            false => changes.recv_timeout(again),
        };
        match changed {
            Ok(changed) => {
                received += 1;
                State::keep_changed_displays(&mut unsaved, &changed);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        match save(&unsaved) {
            Ok(left) => {
                let mut names: Vec<_> = unsaved.drain(..).map(|display| display.name).collect();
                names.retain(|name| !left.contains(&displays::output_root(name)));
                let mut stored = stored.lock().unwrap_or_else(PoisonError::into_inner);
                stored.extend(names.into_iter().map(|name| (name, received)));
            }
            Err(err) => tracing::error!(%err, "the displays are yet to be saved"),
        }
    }
}

impl State {
    pub fn new(config: Config, dbus_tx: crossbeam_channel::Sender<SeqEvent>) -> Self {
        let workspace_names = config.workspace_names.clone();
        // Review finding I4: report unusable bindings once, here, instead of
        // from inside the per-key-press lookup.
        input::warn_about_keybindings(&config.keybindings);

        Self {
            window_manager: WindowManager::new(workspace_names),
            config,
            dbus_tx,
            wayland: crate::wayland::Wayland::new(),
            start_time: Instant::now(),
            wallpaper: WallpaperState::new(),
            snap_preview: None,
            snap_preview_rect: None,
            outputs: HashMap::new(),
            next_output_index: 0,
            turns: 0,
            frames: 0,
            fullscreen_saved_geometry: HashMap::new(),
            floating: HashMap::new(),
            gone_outputs: Vec::new(),
            window_outputs: HashMap::new(),
            alt_tab: input::AltTabMachine::new(),
            drag: input::DragMachine::new(),
            resize: input::ResizeMachine::new(),
            held: None,
            loosened: None,
            quitting: false,
            session_locked: false,
            lock_screen: Default::default(),
            socket: None,
            pointer_location: (0, 0),
            pointer_pressed: false,
            held_buttons: HashSet::new(),
            grip: None,
            grip_shield: None,
            size_limits: HashMap::new(),
            resized: HashMap::new(),
            tapping: None,
            pointer_at: None,
            // M7 input mirrors, feeding `Snapshot.cursor_visible` /
            // `cursor_pos` / `touch_active` (see each field's doc).
            // `cursor_visible: false` is the truthful boot state: the
            // crate applies the first cursor image on the first pointer
            // motion (`ensure_cursor_image`), so before that the cursor
            // is `Hidden`. `cursor_pos: None` for the same reason: the
            // model has observed no cursor position yet.
            touch_active: false,
            cursor_visible: false,
            cursor_pos: None,
            registry: None,
            app_dirs: entry::app_dirs(),
            config_reload_tx: None,
            config_reload_rx: None,
            output_ids: HashMap::new(),
            last_commit: HashMap::new(),
            last_damage: HashMap::new(),
            damage_log: Vec::new(),
            commit_log: Vec::new(),
            last_request: HashMap::new(),
            pending_test_action: None,
            off_outputs: HashMap::new(),
            arrangement: Arrangement::default(),
            asked_unread: Vec::new(),
            stand_in: Vec::new(),
            outputs_changed: false,
            outputs_moved: false,
            relight: None,
            reshaped: Vec::new(),
            #[cfg(test)]
            in_loop: None,
            displays_loaded: true,
            changed_displays: Default::default(),
            display_saves: Default::default(),
            display_saver: None,
            loading: None,
            cannot_disable_for_test: false,
            cannot_light_for_test: Default::default(),
            stuck_output_for_test: Default::default(),
            background: None,
            shutdown_source: None,
            cmd_rx: None,
            cmd_wake_source: None,
            config_reload_wake_source: None,
            config_reload_wake: None,
            wallpaper_rx: None,
            wallpaper_received: false,
            wallpaper_wake_source: None,
            wallpaper_wake: None,
            wallpaper_nodes: HashMap::new(),
            fonts: std::cell::OnceCell::new(),
            title_rasters: HashMap::new(),
            title_icons: crate::icons::TitleIcons::from_env(),
            icon_wake_source: None,
            next_title_generation: 0,
            pending_decorations: HashMap::new(),
            opening: HashMap::new(),
            layers: HashMap::new(),
            layer_homes: HashMap::new(),
            hidden_bars: HashSet::new(),
            inhibitors: HashMap::new(),
            told_inhibited: false,
            recording: None,
            recording_wake: None,
            quit_was_kept: false,
            layer_focus: None,
            next_layer_sequence: 0,
            popups: HashMap::new(),
            popup_stack: Vec::new(),
            popups_dismissed: 0,
            next_popup_sequence: 0,
            focus_before_popup: None,
            focus_at_popup: (None, None),
            seat_sync_owed: false,
            button_glyph_cache: HashMap::new(),
            ssd_hover: None,
            ssd_press: None,
            xwayland_windows: HashMap::new(),
            override_redirect: HashMap::new(),
            or_keyboard_stack: Vec::new(),
            layer_over_menus: false,
            window_over_menus: None,
            xwayland_display: None,
            input_popup_nodes: HashMap::new(),
            preedit_overlay: None,
        }
    }

    /// Wire up the config-reload result channel. Both halves are kept: the
    /// sender goes to the worker thread `spawn_config_reload` spins up, and
    /// the loop drains the receiver itself (via `drain_config_reload`) now
    /// that there is no event-source abstraction to do it.
    pub fn set_config_reload_sender(&mut self, tx: crossbeam_channel::Sender<Option<Config>>) {
        self.config_reload_tx = Some(tx);
    }

    /// Keep the receiving half so [`Self::drain_config_reload`] has
    /// somewhere to read from. Separate from `set_config_reload_sender`
    /// because the tests wire only the sender and read the receiver
    /// themselves.
    pub fn set_config_reload_receiver(&mut self, rx: crossbeam_channel::Receiver<Option<Config>>) {
        self.config_reload_rx = Some(rx);
    }

    /// Apply any config a reload worker has finished loading.
    ///
    /// Called once per event-loop turn. Non-blocking: `try_recv` on an empty
    /// channel is the overwhelmingly common case and must cost nothing.
    pub fn drain_config_reload(&mut self) {
        let Some(rx) = self.config_reload_rx.as_ref() else {
            return;
        };
        let Ok(loaded) = rx.try_recv() else {
            return;
        };
        let is_asked_again = self.loading.take() == Some(true);
        if let Some(cfg) = loaded {
            let _ = self.apply_reloaded_config(cfg);
        }
        // It may have been read before what the other request was for.
        if is_asked_again {
            self.spawn_config_reload();
        }
    }

    /// Apply the wallpaper decode worker's result, if it has sent one.
    ///
    /// Called once per event-loop turn, the same shape as
    /// `drain_config_reload`: non-blocking (`try_recv` on an empty channel
    /// is the overwhelmingly common case, both before the worker finishes
    /// and forever after, since it sends exactly one result and exits), and
    /// panic-free on a disconnected sender -- `spawn_wallpaper_decode`'s
    /// thread has either not sent yet, sent once, or panicked, and none of
    /// those is a reason for this handler to abort the process.
    pub fn drain_wallpaper(&mut self) {
        let Some(rx) = self.wallpaper_rx.as_ref() else {
            return;
        };
        match rx.try_recv() {
            Ok(image) => {
                self.wallpaper.set_decoded(image);
                self.wallpaper_received = true;
                self.sync_wallpaper_nodes();
            }
            // Review finding M4: `Disconnected` means two different things
            // depending on `wallpaper_received`. Before a result has ever
            // arrived, the worker exiting without sending one really is
            // abnormal (a panic) and is worth a warn. After one has arrived,
            // the sender dropping is just the worker reaching the end of its
            // one-shot lifetime -- `spawn_wallpaper_decode` sends exactly
            // once and returns -- and this arm is reached on every
            // subsequent turn's poll, so warning here would be a false
            // "likely panicked" on every turn of an otherwise healthy,
            // long-idle compositor.
            Err(crossbeam_channel::TryRecvError::Disconnected) if !self.wallpaper_received => {
                tracing::warn!(
                    "wallpaper decode worker thread exited without producing a result \
                     (it likely panicked); wallpaper stays solid-color"
                );
                // Only warn once: this arm's condition would otherwise stay
                // true and re-fire the same warn on every future turn too.
                self.wallpaper_received = true;
            }
            Err(crossbeam_channel::TryRecvError::Disconnected) => {}
            Err(crossbeam_channel::TryRecvError::Empty) => {}
        }
    }

    /// How many wallpaper buffer nodes are currently tracked. Introspection
    /// for tests -- nothing in a real boot needs to count these itself
    /// (mirrors `Wayland::ssd_rect_count`).
    pub fn wallpaper_node_count(&self) -> usize {
        self.wallpaper_nodes.len()
    }

    /// Creates/updates one wallpaper buffer node per output from the
    /// decoded image, cropped to fill (`render::wallpaper_source`); removes
    /// nodes for outputs that are gone. Idempotent -- calling this again
    /// with nothing changed just re-sets each node's position/size and
    /// re-lowers it, which are all no-ops on an already-correct scene.
    ///
    /// **Contract (task 7/14): nodes are never pixel-refreshed in place.**
    /// The existing-node branch below only repositions/resizes; it never
    /// calls `update_buffer` (or re-creates the node) to show a *different*
    /// image's pixels under an unchanged output index. That branch was
    /// unreachable until task 14 gave `apply_reloaded_config` a wallpaper
    /// swap path -- reachable now, so the contract has to be stated rather
    /// than left implicit: a wallpaper change must clear first
    /// (`wallpaper.set_decoded(None)` + a call here to tear every node
    /// down) before the fresh decode's result calls this again to rebuild
    /// them. `apply_reloaded_config` enforces exactly that ordering; nothing
    /// here checks it, so a caller that skips the clear would silently keep
    /// showing the old image at the old node's size/position rather than
    /// picking up the new one.
    ///
    /// Called whenever either side of the sync could have changed: a fresh
    /// decode landing (`drain_wallpaper`), or the output set changing
    /// (`OutputHandler::new_output`/`destroyed`). Not a model mutation --
    /// these are scene bookkeeping only, so this never touches
    /// `window_manager` or emits an event (the exactly-one-event-per-mutation
    /// invariant has nothing to say about a rect existing on screen).
    ///
    /// With no runtime attached (every unit test that never calls
    /// `wayland.attach`), every `wlr` call below is a no-op that returns
    /// `None`/does nothing, so this degrades to a harmless no-op that also
    /// never populates `wallpaper_nodes` -- there is no `BufferId` a real
    /// call could have returned to put in the map.
    pub fn sync_wallpaper_nodes(&mut self) {
        let Some(runtime) = self.wayland.runtime().cloned() else {
            return;
        };

        let Some(img) = self.wallpaper.decoded() else {
            // No decoded image (pre-decode, or a decode that failed): tear
            // every node down and fall back to the solid background rect.
            // `remove_buffer` tolerates a stale id (already gone via its own
            // toplevel teardown, though wallpaper nodes are root buffers so
            // that specific race does not apply here) -- just `None`, never
            // a panic.
            for (_, node) in self.wallpaper_nodes.drain() {
                runtime.remove_buffer(node);
            }
            return;
        };

        let width = img.width() as i32;
        let height = img.height() as i32;
        // Never panic in handler-reachable code: a zero-dimension decode
        // (which `image` should never actually produce, but nothing here
        // proves it can't) skips every output rather than handing wlroots a
        // buffer `add_buffer`/`update_buffer` would reject anyway.
        if width == 0 || height == 0 {
            return;
        }
        let rgba = img.as_raw().as_slice();

        // Freshly created nodes, in creation order. Collected rather than
        // lowered inline because the lowering *order* is the whole
        // correctness question here -- see `wallpaper_lower_plan`.
        let mut created: Vec<wlr::BufferId> = Vec::new();
        let size = img.dimensions();
        let put = |node: wlr::BufferId, on: Rectangle| {
            runtime.set_buffer_position(node, on.x, on.y);
            runtime.set_buffer_dest_size(node, on.width, on.height);
            let source = render::wallpaper_source(size, on);
            if let Some(node) = runtime.buffer_node(node) {
                runtime.set_scene_buffer_source_box(node, Some(source));
            }
        };
        for (index, surface) in &self.outputs {
            if let Some(&node) = self.wallpaper_nodes.get(index) {
                put(node, surface.geometry);
            } else {
                // In a band, not at the scene's root: a locked session hides the
                // bands.
                match runtime.add_buffer_in_band(wlr::Band::Background, width, height, rgba) {
                    Some(node) => {
                        put(node, surface.geometry);
                        created.push(node);
                        self.wallpaper_nodes.insert(*index, node);
                    }
                    // Finding 5, errors: the failure used to be silently
                    // dropped, leaving that output with no wallpaper node
                    // and no trace of why -- named with the output index so
                    // a multi-output setup's log points at the one output
                    // actually missing its wallpaper.
                    None => {
                        tracing::warn!(
                            output = index,
                            "failed to create wallpaper buffer node for output"
                        );
                    }
                }
            }
        }
        // Review finding C1: every wallpaper node used to be lowered inline
        // right here, *after* `lib.rs::run()` had already lowered the
        // opaque background rect at boot -- and `lower_*_to_bottom` moves
        // its target to the very bottom of the band's children, so the
        // most recently lowered node wins the bottom. That put every
        // wallpaper node *underneath* the full-output opaque rect and the
        // wallpaper was never visible at all. The background rect goes
        // last now, which is what actually puts it at the very bottom and
        // leaves the wallpaper directly above it -- solid color as the
        // pre-decode/decode-failure fallback, not a permanent occlusion.
        for step in wallpaper_lower_plan(created.len(), self.background.is_some()) {
            match step {
                LowerStep::Wallpaper(i) => {
                    if let Some(&node) = created.get(i) {
                        runtime.lower_buffer_to_bottom(node);
                    }
                }
                LowerStep::Background => {
                    if let Some(bg) = self.background {
                        runtime.lower_rect_to_bottom(bg);
                    }
                }
            }
        }

        // Drop nodes for outputs that are gone.
        let gone: Vec<u32> = self
            .wallpaper_nodes
            .keys()
            .filter(|index| !self.outputs.contains_key(index))
            .copied()
            .collect();
        for index in gone {
            if let Some(node) = self.wallpaper_nodes.remove(&index) {
                runtime.remove_buffer(node);
            }
        }
    }

    /// Reconcile the snap-preview scene rect with `self.snap_preview`:
    /// create it (accent color at 35% alpha, premultiplied) the moment a
    /// drag starts showing a target, reposition/resize it in place as the
    /// target changes, and remove it the moment there is no longer one to
    /// show.
    ///
    /// Call this immediately after every assignment to `snap_preview` --
    /// the two fields are meant to be read as one unit, and nothing else
    /// keeps them in sync. With no runtime attached (every unit test that
    /// never calls `wayland.attach`) this is a no-op, the same degradation
    /// `sync_wallpaper_nodes` documents for the identical reason: there is
    /// no `RectId` a real call could have returned to put in
    /// `snap_preview_rect`.
    pub fn sync_snap_preview(&mut self) {
        let Some(runtime) = self.wayland.runtime().cloned() else {
            return;
        };
        let accent = render::hex_to_rgba(&self.config.appearance.palette.accent);
        let color = premultiply(accent, 0.35);
        match self.snap_preview {
            Some(rect) => match self.snap_preview_rect {
                Some(id) => {
                    runtime.set_rect_color(id, color);
                    runtime.set_rect_position(id, rect.x, rect.y);
                    runtime.set_rect_size(id, rect.width, rect.height);
                }
                None => {
                    let band = wlr::Band::Toplevel;
                    if let Ok(id) = runtime.add_rect_in_band(band, rect.width, rect.height, color) {
                        runtime.set_rect_position(id, rect.x, rect.y);
                        self.snap_preview_rect = Some(id);
                        self.restack_snap_preview();
                    }
                }
            },
            None => {
                if let Some(id) = self.snap_preview_rect.take() {
                    runtime.remove_rect(id);
                }
            }
        }
    }

    /// Put the preview of a snap right below the window that is dragged. The windows stay in
    /// their order.
    fn restack_snap_preview(&mut self) {
        let runtime = self.wayland.runtime();
        let (Some(rect), Some(dragged)) = (self.snap_preview_rect, self.drag.window_id()) else {
            return;
        };
        if let Some(runtime) = runtime {
            runtime.raise_rect(rect);
        }
        let painted = self.window_manager.painted_windows().map(|w| w.id);
        let mut above: Vec<WindowId> = painted.take_while(|id| *id != dragged).collect();
        above.push(dragged);
        for id in above.into_iter().rev() {
            self.raise(id);
        }
    }

    /// Ask the event loop to stop.
    ///
    /// Sets the same flag `apply_action("quit")` does rather than signalling a
    /// loop handle, because the loop is now driven by `wlr` and asks the state
    /// whether to stop (`LoopHandler::should_stop`) instead of being told.
    pub fn stop(&mut self) {
        self.quitting = true;
    }

    /// Record an output's geometry. Backends call this once they know the mode.
    ///
    /// The smithay version of this also created a protocol global and mapped
    /// the output into a `Space`; both now belong to the compositor library
    /// (the global comes with the backend, the placement with the scene's
    /// output layout), so all that is left here is the geometry map that
    /// `snap`, `set_fullscreen_target`, `set_maximized_target` and
    /// `handle_pointer_motion` read.
    pub fn create_output(&mut self, index: u32, geometry: icedtea_contract::Rectangle) {
        self.outputs.insert(index, OutputSurface::new(geometry));
        self.outputs_changed = true;
    }

    /// The output whose box contains the pointer; falls back to the lowest
    /// index. Placement (cascade origin, maximize/fullscreen/snap target)
    /// uses this instead of the implicit single output, so every one of
    /// those consumers moves with the pointer once a second output exists.
    ///
    /// With no attached runtime (every unit test in this file, and any
    /// caller ahead of `wayland.attach`), `pointer_position` is unavailable
    /// -- the fallback path also covers a pointer that landed outside every
    /// known output's box, which can happen for an instant right after a
    /// hotplug removes the one it was over.
    pub fn output_for_pointer(&self) -> Option<u32> {
        if let Some(runtime) = self.wayland.runtime() {
            let (px, py) = runtime.pointer_position();
            let (px, py) = (px as i32, py as i32);
            let hit = self
                .outputs
                .iter()
                .find(|(_, out)| out.geometry.contains(px, py));
            if let Some((&idx, _)) = hit {
                return Some(idx);
            }
        }
        self.outputs.keys().min().copied()
    }

    /// The output that a window at `geometry` belongs to by what it shows
    /// there: see [`remoteness`]. `None` without any output.
    ///
    /// Review finding J1: `arrange_layers` used to re-home every
    /// maximized window through `output_for_pointer` alone, which is a
    /// *pointer*-driven disambiguator every one of its other callers gets
    /// to use because they all run inside a user-initiated action
    /// (maximize, snap, drag) where the pointer genuinely names the
    /// window in question. `arrange_layers` runs from an unrelated
    /// client's layer-surface commit -- a status bar's clock tick is
    /// enough -- so the pointer carries no information about which
    /// maximized window is being re-laid-out, and using it teleported a
    /// maximized window on output 1 onto output 0's `usable` rect the
    /// moment a panel on output 1 committed while the pointer merely
    /// happened to be sitting over output 0. The window's own frame
    /// is what actually names its output, as in [`Self::followed`].
    fn output_for_window(&self, geometry: Rectangle) -> Option<u32> {
        let outputs = self.outputs.iter();
        let nearest = outputs.min_by_key(|(on, out)| (remoteness(geometry, out.geometry), **on));
        nearest.map(|(on, _)| *on)
    }

    /// Finding 4, maintainability: the `usable` rect of whatever output
    /// [`Self::output_for_pointer`] names, extracted once rather than
    /// inlined at each pointer-correct call site (`snap`,
    /// `handle_pointer_motion`, `new_toplevel`'s cascade placement) --
    /// those genuinely run inside a user-initiated, pointer-driven action
    /// (see `output_for_window`'s own doc for the distinction from a
    /// client-request/D-Bus path, which is not one of these). `None` when
    /// no output resolves at all.
    fn usable_geo_for_pointer(&self) -> Option<Rectangle> {
        self.output_for_pointer()
            .and_then(|idx| self.outputs.get(&idx))
            .map(|o| o.usable)
    }

    /// Recompute every output's `usable` rect from its layer surfaces'
    /// exclusive zones, then have the windows follow what changed of any
    /// output: see [`Self::settle_windows`]. A panel that redraws its clock
    /// changes nothing, and costs no window a `configure` (review finding M4).
    ///
    /// Reset-then-fold: every output's `usable` starts back at `geometry`
    /// (a panel that shrank its zone, moved output, unmapped, or was
    /// destroyed must give its space back, not just never claim more of
    /// it) and each *mapped* (review finding J2 -- an unmapped surface
    /// reserves nothing, see [`LayerEntry::mapped`]'s doc) layer entry's
    /// positive exclusive zone shrinks the respective edge via
    /// `fold_exclusive_zone` -- `exclusive <= 0` reserves nothing, per
    /// wlr-layer-shell's own definition (see [`LayerEntry::exclusive`]'s
    /// doc).
    pub fn arrange_layers(&mut self) {
        self.fit_background();
        self.place_lock_notice();
        for output in self.outputs.values_mut() {
            output.usable = output.geometry;
        }
        for entry in self.layers.values() {
            if !entry.mapped {
                continue;
            }
            let Some(output) = self.outputs.get_mut(&entry.output) else {
                continue;
            };
            output.usable =
                fold_exclusive_zone(output.usable, entry.anchor, entry.exclusive, entry.margin);
        }

        // Re-review finding Minor-1: the fold above can change a *later*
        // (higher-`sequence`) mapped panel's own placement input --
        // `usable_before`'s output -- without that panel ever committing
        // itself, e.g. an earlier panel growing its zone or unmapping.
        // Nothing else would ever re-offer it a fresh placement, so it
        // stayed positioned where it was last configured until its own
        // next commit happened to come along. Reconfiguring every mapped
        // panel here closes that, and does not reopen M4's storm class:
        // `configure_layer` only actually sends when the computed
        // placement differs from the one it last sent (`LayerEntry::
        // last_configured`), so an arrange pass that changed nothing for
        // a given panel costs one comparison, not a wire round trip.
        let mapped_layers: Vec<wlr::LayerSurfaceId> = self
            .layers
            .iter()
            .filter(|(_, e)| e.mapped)
            .map(|(&id, _)| id)
            .collect();
        for id in mapped_layers {
            self.configure_layer(id);
        }

        self.settle_windows();
        self.emit_pending();

        // Every output's `usable` rect was just recomputed, and that rect *is*
        // the popup constraint box -- a panel appearing, resizing or leaving
        // re-places every reactive popup on that output, whatever it hangs
        // off.
        for root in self.popup_roots() {
            self.reconstrain_popups(root);
        }
    }

    /// The `usable` rect for `output_idx` as every *other*, mapped,
    /// positive-exclusive-zone entry whose [`LayerEntry::sequence`] is
    /// strictly less than `before` has already carved it -- `None` if
    /// `output_idx` names no live output.
    ///
    /// This is [`Self::configure_layer`]'s N6 fix: `arrange_layers`'
    /// `output.usable` already folds *every* entry together (itself
    /// included), which is right for "how much space is left for
    /// windows" but wrong as a placement base for an individual panel --
    /// self-excluding shrinks a panel by its own reservation, and folding
    /// every other entry with no ordering stacks two same-edge panels on
    /// top of each other rather than one beside the other. Folding only
    /// entries ordered strictly before this one gives a deterministic
    /// stack instead: whichever panel was announced first sits flush
    /// against the edge, the next stacks outward from it.
    fn usable_before(&self, output_idx: u32, before: u64) -> Option<Rectangle> {
        let mut rect = self.outputs.get(&output_idx)?.geometry;
        for entry in self.layers.values() {
            if entry.output != output_idx || entry.sequence >= before || !entry.mapped {
                continue;
            }
            rect = fold_exclusive_zone(rect, entry.anchor, entry.exclusive, entry.margin);
        }
        Some(rect)
    }

    /// Pure half of `configure_layer` (task 7): choose `id`'s layer
    /// surface's `(width, height, x, y)` for its output box, the
    /// placement rule from task 20's brief, without touching
    /// `last_configured` or sending anything over the wire. Extracted so
    /// the rule itself -- particularly N7, honoring `desired_size` on
    /// whichever axis is not anchored to both of its edges -- is directly
    /// unit-testable without a live `wlr::Runtime`; `configure_layer` is
    /// now compute-then-send: call this, then decide whether to record
    /// and answer.
    ///
    /// `None`, panic-free, if the entry or its output has vanished (a
    /// commit racing a hotplug-removed output, or the `NO_OUTPUT`
    /// sentinel -- see [`LayerEntry::output`]'s doc).
    pub fn compute_layer_placement(&self, id: wlr::LayerSurfaceId) -> Option<(u32, u32, i32, i32)> {
        let entry = self.layers.get(&id)?;
        let (output_idx, sequence, a, (desired_w, desired_h)) =
            (entry.output, entry.sequence, entry.anchor, entry.size);
        // N6: placed against the space every earlier-announced panel on
        // this output has already carved, not the raw output box --
        // otherwise two same-edge exclusive panels draw on top of each
        // other. See `usable_before`'s own doc.
        let mut box_ = self.usable_before(output_idx, sequence)?;
        // Margins inset each *anchored* edge (wlr-layer-shell: a margin on
        // an edge the surface is not anchored to has no effect).
        let (m_top, m_right, m_bottom, m_left) = entry.margin;
        let inset = |anchored: bool, m: i32| if anchored { m } else { 0 };
        let (dl, dr) = (inset(a.left, m_left), inset(a.right, m_right));
        let (dt, db) = (inset(a.top, m_top), inset(a.bottom, m_bottom));
        box_.x = box_.x.saturating_add(dl);
        box_.width = box_.width.saturating_sub(dl).saturating_sub(dr).max(0);
        box_.y = box_.y.saturating_add(dt);
        box_.height = box_.height.saturating_sub(dt).saturating_sub(db).max(0);

        // Placement is per-axis and independent (review finding I3) -- see
        // `layer_axis_placement`. The rule task 20 shipped keyed on
        // `a.top != a.bottom` / `a.left != a.right` for the *whole*
        // placement, which spanned a corner-anchored notification across
        // the full output width (discarding its desired width outright) and
        // dropped a four-edge-anchored 0x0 locker into a centered 200x200
        // box instead of filling the output.
        let (w, x) = layer_axis_placement(a.left, a.right, desired_w, box_.x, box_.width);
        let (h, y) = layer_axis_placement(a.top, a.bottom, desired_h, box_.y, box_.height);

        let (w, h) = (w.max(0) as u32, h.max(0) as u32);
        Some((w, h, x, y))
    }

    /// Announce a popup to the model.
    ///
    /// Drops the popup outright when its host is not something this
    /// compositor models -- an unbound toplevel, a layer surface already
    /// forgotten, or a parent popup that died between the two `new_popup`
    /// signals. That is the untrusted-client posture the rest of this file
    /// takes (contract §9): a client can drive any of the three, and none of
    /// them is a reason to fabricate a root.
    ///
    /// `grabbing` is whatever `new_popup`'s caller already knows, which in
    /// production is `Popup::grab_requested()` read at `new_popup` time --
    /// and that read is unreliable there. `xdg_popup.grab` (which is what
    /// sets `wlr_xdg_popup.seat`, the field `grab_requested` reads) is a
    /// *separate*, later protocol request than the `get_popup` request whose
    /// processing fires `new_popup`, so a grabbing popup's very first
    /// `record_popup` call always sees `grabbing == false` here even though
    /// the client did send `grab` (xdg-shell only requires it to precede the
    /// first *commit*, not `get_popup`). `reconcile_popup_grab`, called from
    /// `popup_initial_commit`, is what corrects `grabbing` and finishes this
    /// method's "only the chain's first popup parks a restore target"
    /// decision once the grab request (if any) is guaranteed to have landed.
    pub(crate) fn record_popup(
        &mut self,
        popup: crate::wayland::PopupKey,
        host: PopupHost,
        grabbing: bool,
    ) {
        let Some(root) = self.popup_root_of_host(host) else {
            tracing::debug!(
                ?popup,
                ?host,
                "ignoring a popup whose host this compositor does not model"
            );
            return;
        };
        let output = self.popup_output_of_root(root);
        let sequence = self.next_popup_sequence;
        self.next_popup_sequence += 1;
        self.popups.insert(
            popup,
            PopupEntry {
                host,
                root,
                output,
                sequence,
                grabbing,
                took_keyboard: false,
                // False until `popup_mapped`, exactly as `LayerEntry::mapped`
                // is: a popup with no buffer yet is not on screen and must not
                // answer `popup_at_point`.
                mapped: false,
                geometry: Rectangle {
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 0,
                },
            },
        );
        self.popup_stack.push(popup);
    }

    /// Finish `record_popup`'s grab bookkeeping once `Popup::grab_requested`
    /// is actually trustworthy (see `record_popup`'s doc on why it cannot be
    /// read at `new_popup` time). A no-op unless the popup both requested a
    /// grab, and has it still, and `record_popup` has not already been
    /// corrected for it -- guards re-entry, since a popup can commit more than
    /// once.
    fn reconcile_popup_grab(&mut self, popup: &wlr::Popup<'_>) {
        let key = crate::wayland::PopupKey::new(popup.id());
        if !self.wayland.popup_has_grab(key) {
            return;
        }
        if let Some(entry) = self.popups.get_mut(&key) {
            entry.grabbing = true;
        }
    }

    /// Note that `popup` has the keyboard, and where that goes after.
    ///
    /// Deviation D3: only a grabbing chain parks a restore target, and only
    /// one that was given the keyboard: any client can ask for a grab. The
    /// whole chain has the one root, so a submenu parks what its menu did.
    fn popup_took_keyboard(&mut self, popup: crate::wayland::PopupKey) {
        let Some(entry) = self.popups.get_mut(&popup) else {
            return;
        };
        entry.took_keyboard = true;
        let root = entry.root;
        if self.focus_before_popup != Some(root) {
            self.focus_before_popup = Some(root);
            self.focus_at_popup = self.model_focus();
        }
    }

    /// What the model has focused, popups aside.
    fn model_focus(&self) -> (Option<WindowId>, Option<wlr::LayerSurfaceId>) {
        (self.focused_id(), self.layer_focus)
    }

    /// The window or layer surface that has the keyboard, itself or with a popup of its own.
    /// `None` if none does: an X11 menu can have it as well.
    fn keyboard_root(&self) -> Option<PopupRoot> {
        if self.focus_before_popup.is_some() {
            return self.focus_before_popup;
        }
        if self.menu_with_keyboard().is_some() {
            return None;
        }
        let layer = self.layer_focus.filter(|_| {
            layer_holds_keyboard_focus(self.layer_focus, &self.layers)
                && !self.promoted_window_has_keyboard()
        });
        let window = self.focused_id();
        let window = window.filter(|&id| self.window_manager.is_visible_id(id));
        layer
            .map(PopupRoot::Layer)
            .or(window.map(PopupRoot::Window))
    }

    /// Drop `popup` from the model. A no-op, panic-free, on a key this
    /// compositor was never told about -- contract §1.3's caveat, which
    /// `layer_surface_destroyed` already takes the same posture towards.
    ///
    pub(crate) fn forget_popup(&mut self, popup: crate::wayland::PopupKey) {
        self.popups.remove(&popup);
        self.popup_stack.retain(|key| *key != popup);
    }

    /// The chain root `popup` belongs to, or `None` if it is not recorded.
    pub fn popup_root(&self, popup: crate::wayland::PopupKey) -> Option<PopupRoot> {
        self.popups.get(&popup).map(|entry| entry.root)
    }

    /// Every popup under `root`, deepest last.
    ///
    /// Sorted by `sequence` rather than by walking `host` links: a chain is
    /// created bottom-up, so creation order *is* depth order, and a sort
    /// cannot loop on a cycle a malicious client might otherwise build out of
    /// `PopupHost::Popup` links.
    pub fn popup_chain(&self, root: PopupRoot) -> Vec<crate::wayland::PopupKey> {
        let mut chain: Vec<(u64, crate::wayland::PopupKey)> = self
            .popups
            .iter()
            .filter(|(_, entry)| entry.root == root)
            .map(|(key, entry)| (entry.sequence, *key))
            .collect();
        chain.sort_unstable_by_key(|(sequence, _)| *sequence);
        chain.into_iter().map(|(_, key)| key).collect()
    }

    /// How many popups the model currently holds. Introspection for tests --
    /// mirrors `ssd_rect_count()`.
    pub fn popup_count(&self) -> usize {
        self.popups.len()
    }

    /// Resolve a host to its chain root, or `None` when the host is not
    /// modelled. A popup host resolves through the parent's own recorded
    /// root, so the walk is one step deep however deep the chain is.
    ///
    fn popup_root_of_host(&self, host: PopupHost) -> Option<PopupRoot> {
        match host {
            PopupHost::Window(id) => self
                .window_manager
                .get(id)
                .map(|window| PopupRoot::Window(window.id)),
            PopupHost::Layer(id) => self
                .layers
                .contains_key(&id)
                .then_some(PopupRoot::Layer(id)),
            PopupHost::Popup(parent) => self.popups.get(&parent).map(|entry| entry.root),
        }
    }

    /// The model output index `root` sits on, or [`NO_OUTPUT`].
    ///
    fn popup_output_of_root(&self, root: PopupRoot) -> u32 {
        match root {
            PopupRoot::Window(id) => self
                .window_manager
                .get(id)
                .and_then(|window| self.output_for_window(window.geometry))
                .unwrap_or(NO_OUTPUT),
            PopupRoot::Layer(id) => self.layers.get(&id).map_or(NO_OUTPUT, |entry| entry.output),
        }
    }

    /// The origin of `root`'s own `wl_surface`, in frame (output-logical)
    /// space.
    ///
    /// For a window that is the **content** rect, not the frame: a
    /// server-decorated window's client surface starts one `TITLE_BAR_HEIGHT`
    /// below the frame's top edge (`decoration::content_rect`), and the scene
    /// node the popup's subtree hangs off is placed there too. For a layer
    /// surface it is the placement `compute_layer_placement` computes.
    ///
    /// `None`, panic-free, when the root or its output has vanished.
    fn root_surface_origin(&self, root: PopupRoot) -> Option<(i32, i32)> {
        match root {
            PopupRoot::Window(id) => {
                let window = self.window_manager.get(id)?;
                let ssd = crate::decoration::has_ssd(
                    &window.app_id,
                    window.client_decorations_requested,
                    window.fullscreen,
                );
                let content = crate::decoration::content_rect(window.geometry, ssd);
                // That is where its window geometry is. A shadow the client
                // draws around it is part of the surface.
                let (x, y) = self.wayland.geometry_offset(id);
                Some((content.x.saturating_sub(x), content.y.saturating_sub(y)))
            }
            PopupRoot::Layer(id) => {
                let (_, _, x, y) = self.compute_layer_placement(id)?;
                Some((x, y))
            }
        }
    }

    /// The constraint box handed to the library's `configure_popup`, **in the
    /// root toplevel/layer surface's coordinate system** (contract ruling R7).
    ///
    /// The box itself is the root's output `usable` rect
    /// ([`OutputSurface::usable`]) -- the same working area tiling and
    /// maximize read, so a panel's menu is clamped exactly where a window
    /// would be -- translated by minus the root's surface origin.
    ///
    /// `None` if the popup is unknown, or its root or that root's output is
    /// gone (including the `NO_OUTPUT` sentinel, which never resolves).
    pub fn popup_constraint_box(&self, popup: crate::wayland::PopupKey) -> Option<Rectangle> {
        let entry = self.popups.get(&popup)?;
        let (origin_x, origin_y) = self.root_surface_origin(entry.root)?;
        let usable = self.outputs.get(&entry.output)?.usable;
        Some(Rectangle {
            x: usable.x.saturating_sub(origin_x),
            y: usable.y.saturating_sub(origin_y),
            width: usable.width,
            height: usable.height,
        })
    }

    /// `Rectangle::contains`, but every addition saturates.
    ///
    /// `icedtea_contract::Rectangle::contains` computes `self.x + self.width`
    /// (and the `y`/`height` equivalent) with plain arithmetic; a positioner
    /// geometry with an `i32::MIN` origin and an `i32::MIN` extent -- both
    /// reachable from a hostile client -- overflows there in a debug build.
    /// `popup_at_point` is the only caller, and only for a `PopupEntry`
    /// geometry, which is exactly that untrusted value.
    fn rect_contains_saturating(rect: Rectangle, x: i32, y: i32) -> bool {
        x >= rect.x
            && x < rect.x.saturating_add(rect.width)
            && y >= rect.y
            && y < rect.y.saturating_add(rect.height)
    }

    /// The topmost mapped popup whose last-known geometry contains `point`
    /// (frame space), or `None`.
    ///
    /// Searched back to front over `popup_stack`, so the most recently
    /// created popup over a point wins -- which is also its scene order, since
    /// a popup's subtree is created above its parent's existing children.
    ///
    /// `None` while the session is locked, matching every other model path
    /// that answers input: the library's own hit test is already rooted at the
    /// lock band while locked (contract §1.5), and this is the model-side
    /// half of the same rule.
    pub fn popup_at_point(&self, point: (i32, i32)) -> Option<crate::wayland::PopupKey> {
        if self.session_locked {
            return None;
        }
        self.popup_stack.iter().rev().copied().find(|key| {
            let Some(entry) = self.popups.get(key) else {
                return false;
            };
            if !entry.mapped {
                return false;
            }
            let Some((origin_x, origin_y)) = self.root_surface_origin(entry.root) else {
                return false;
            };
            // Saturating: both the point and the origin are ultimately
            // client-controlled, and `Rectangle::contains` on a saturated
            // coordinate is merely wrong, not a crash.
            //
            // Reconciliation (Task 4): `icedtea_contract::Rectangle::contains`
            // itself computes `self.x + self.width` with plain arithmetic, so
            // a hostile positioner's `i32::MIN` origin plus `i32::MIN` extent
            // overflows there regardless of how the point is translated. This
            // crate cannot edit the contract crate from this task, so
            // `rect_contains_saturating` below is the same test with every
            // addition also saturating.
            Self::rect_contains_saturating(
                entry.geometry,
                point.0.saturating_sub(origin_x),
                point.1.saturating_sub(origin_y),
            )
        })
    }

    /// Unconstrain `popup` against its current constraint box and answer it
    /// with a configure. A no-op on any miss -- no runtime, no entry, no
    /// output, or a surface that is not `initialized` yet.
    fn configure_popup_now(&mut self, popup: crate::wayland::PopupKey) {
        let Some(constraint) = self.popup_constraint_box(popup) else {
            return;
        };
        if !self.wayland.configure_popup(popup, constraint) {
            tracing::trace!(
                ?popup,
                "popup not configured yet -- not initialized, or already gone"
            );
        }
    }

    /// Re-read where `popup` actually is and store it. See
    /// `Wayland::popup_geometry` for why this is committed rather than
    /// scheduled state.
    fn refresh_popup_geometry(&mut self, popup: crate::wayland::PopupKey) {
        let Some(geometry) = self.wayland.popup_geometry(popup) else {
            return;
        };
        if let Some(entry) = self.popups.get_mut(&popup) {
            entry.geometry = geometry;
        }
    }

    /// Re-run unconstrain + configure for every **reactive** popup under
    /// `root`, parents before children.
    ///
    /// Called from the two places a root's surface can move under a live
    /// popup: `sync_window_to_scene` (every geometry push, including each
    /// frame of a drag) and `arrange_layers` (a panel appearing, resizing or
    /// leaving changes every output's usable area, which is the constraint
    /// box itself). Non-reactive popups are left alone: the client did not
    /// ask to be re-placed, and re-placing one would move a menu out from
    /// under the pointer.
    pub fn reconstrain_popups(&mut self, root: PopupRoot) {
        for popup in self.popup_chain(root) {
            if !self.wayland.popup_is_reactive(popup) {
                continue;
            }
            self.configure_popup_now(popup);
            self.refresh_popup_geometry(popup);
        }
    }

    /// Give the keyboard to the topmost popup that asked for it, if there is
    /// one: xdg-shell promises it that, and wlroots' grab only keeps the focus
    /// from moving. To be called when a popup comes or goes.
    fn sync_popup_focus(&mut self) {
        let grabbing = self.grabbing_popups();
        for popup in grabbing {
            let took = self.change_keyboard_focus(|rt| {
                crate::wayland::Wayland::focus_popup_keyboard(rt, popup)
            });
            match took {
                None => return,
                Some(Some(())) => {
                    self.popup_took_keyboard(popup);
                    return;
                }
                Some(None) => {
                    let entry = self.popups.get(&popup);
                    if entry.is_some_and(|entry| !entry.took_keyboard) {
                        // Denied, for one because the user did nothing in its
                        // client. xdg-shell has the popup dismissed then.
                        tracing::debug!(?popup, "dismissing a popup that may not have a grab");
                        self.popups_dismissed += self.wayland.dismiss_popup(popup);
                    }
                }
            }
        }
    }

    /// Give the keyboard to a layer surface that just came to ask for it.
    /// `None` without a runtime, `Some(false)` if it could not have it.
    ///
    /// An open menu would keep it, so that closes, as for a click elsewhere,
    /// and its parent does not get the focus back. One of the surface's own
    /// stays, as does any if the surface only takes keys on demand, and hands
    /// the keyboard on when it closes. So does a drag when it ends.
    fn focus_new_layer(&mut self, id: wlr::LayerSurfaceId) -> Option<bool> {
        // One that asked for its grab late is only noted as it shows.
        let popups = self.popups.iter();
        let menus =
            popups.filter(|(key, entry)| entry.grabbing || self.wayland.popup_has_grab(**key));
        let mut roots: HashSet<PopupRoot> = menus.map(|(_, entry)| entry.root).collect();
        roots.remove(&PopupRoot::Layer(id));
        let rt = self.wayland.runtime();
        if !rt.is_none_or(|rt| rt.layer_surface_wants_keyboard_now(id)) {
            roots.clear();
        }
        for root in &roots {
            for popup in self.popup_chain(*root) {
                self.popups_dismissed += self.wayland.dismiss_popup(popup);
            }
            if self.focus_before_popup == Some(*root) {
                self.focus_before_popup = None;
            }
        }
        if self.runtime_has_explicit_grab() {
            // Not one that only takes it on demand, from one that wants it.
            let wants = |id| rt.is_some_and(|rt| rt.layer_surface_wants_keyboard_now(id));
            let holder = self
                .layer_focus
                .filter(|_| layer_holds_keyboard_focus(self.layer_focus, &self.layers));
            if holder.is_some_and(|holder| holder != id && wants(holder)) && !wants(id) {
                return Some(false);
            }
            self.seat_sync_owed = true;
            return Some(true);
        }
        let took = self.change_keyboard_focus(|rt| rt.focus_layer_keyboard(id).is_some());
        if took == Some(false) && !roots.is_empty() {
            // The menus' window, then, if not at once.
            self.sync_seat_focus();
        }
        took
    }

    /// Note that layer surface `id` was given the keyboard.
    fn set_layer_focus(&mut self, id: wlr::LayerSurfaceId) {
        self.layer_focus = Some(id);
        self.layer_over_menus = true;
        self.window_over_menus = None;
    }

    /// The popups that are on screen and asked for a grab, last opened first.
    fn grabbing_popups(&self) -> Vec<crate::wayland::PopupKey> {
        // Popups can outlive their grab: a click outside ends it, and their
        // client closes them after.
        if !self.runtime_has_explicit_grab() {
            return Vec::new();
        }
        let mut popups = self.popup_stack.clone();
        popups.reverse();
        popups.retain(|popup| {
            let entry = self.popups.get(popup);
            entry.is_some_and(|entry| entry.mapped && entry.grabbing)
        });
        popups
    }

    /// Hand keyboard focus back to the chain's root once no popup of it has a
    /// grab any more; a tooltip may outlive the menu.
    ///
    /// Only a grabbing chain ever parks a target (deviation D3), so this is a
    /// no-op for tooltips and non-modal popovers. Points focus at the
    /// **parent**, not at the pointer position: the click that dismissed a
    /// menu commonly lands on some other window, and inheriting that as the
    /// new focus is exactly the behaviour spec §2 rules out.
    ///
    /// A root that died while its chain was up (the window closed under the
    /// menu) drops the target and re-derives the seat from the model instead,
    /// and so does a panel that takes no keyboard itself, or a focus that was
    /// moved by something other than a click while the menu was up.
    fn restore_focus_after_popups(&mut self) {
        // Still up while the last popup goes off screen, for one. Later then:
        // in `grab_ended`.
        if self.runtime_has_explicit_grab() {
            return;
        }
        let Some(root) = self.focus_before_popup else {
            // The window is gone, or its popup never had the keyboard, but its
            // grab was in the way of somebody else's.
            if self.seat_sync_owed {
                self.sync_seat_focus();
            }
            return;
        };
        let mut popups = self.popups.values();
        if popups.any(|entry| entry.root == root && entry.grabbing) {
            return;
        }
        self.focus_before_popup = None;
        if self.focus_at_popup != self.model_focus() {
            self.sync_seat_focus();
            return;
        }
        match root {
            PopupRoot::Window(id) if self.window_manager.get(id).is_some() => {
                let previous = self.focused_id();
                // An explicit toplevel-focus assertion, so `layer_focus` is
                // released first -- see `release_layer_focus`'s own doc.
                self.release_layer_focus();
                if self.window_manager.focus(id).is_some() {
                    self.sync_focus_change(previous);
                } else {
                    // It is not on screen.
                    self.sync_seat_focus();
                }
                self.emit_pending();
            }
            PopupRoot::Layer(id)
                if self.layers.get(&id).is_some_and(|l| l.interactive)
                    && self.menu_with_keyboard().is_none() =>
            {
                // Through the focus helper: restoring layer focus can itself
                // move the seat off a composing text input.
                let took = self
                    .change_keyboard_focus(|rt| rt.focus_layer_keyboard(id))
                    .is_some_and(|took| took.is_some());
                if took {
                    self.set_layer_focus(id);
                } else {
                    self.sync_seat_focus();
                }
            }
            _ => self.sync_seat_focus(),
        }
    }

    /// Whether wlroots currently has an explicit seat grab up -- an xdg-popup
    /// grab or a drag-and-drop grab.
    fn runtime_has_explicit_grab(&self) -> bool {
        self.wayland.has_explicit_grab()
    }

    /// Drop every popup under `root`, and any focus-restore target pointing
    /// at it.
    ///
    /// wlroots frees a dying parent's popups with it, and the per-popup
    /// `destroy` signals may or may not reach a handler first; the model has
    /// to be correct either way. Called from `forget_toplevel` and
    /// `layer_surface_destroyed`.
    fn forget_popups_of_root(&mut self, root: PopupRoot) {
        for popup in self.popup_chain(root) {
            self.forget_popup(popup);
        }
        if self.focus_before_popup == Some(root) {
            self.focus_before_popup = None;
            // The keyboard may be on a popup that is gone with it.
            self.seat_sync_owed = true;
        }
    }

    /// Dismiss every popup chain whose root window the compositor has just
    /// taken off screen -- minimized, moved to another workspace, or left
    /// behind by a workspace switch.
    ///
    /// A menu is otherwise only ever closed by its own client (Escape is
    /// client-side, contract focus rule 5), by wlroots' popup grab on a press
    /// outside a *grabbing* chain (§1.6), or by its parent dying
    /// (`forget_popups_of_root`). None of those fires when the **compositor**
    /// hides the parent: the popup's scene subtree goes invisible with it, but
    /// the popup is still alive, the client still believes its menu is open,
    /// and a grabbing chain keeps wlroots' seat grab up over a surface nobody
    /// can see or click. So the compositor closes them itself -- which is the
    /// decision `Wayland::dismiss_popup` exists for, and the only path in this
    /// compositor that reaches `Runtime::dismiss_popup`.
    ///
    /// Deepest-first is the library's job and non-negotiable:
    /// `xdg_popup.destroy` on a popup with live children is a protocol error.
    /// `compositor/tests/popups.rs`'s
    /// `destroying_a_parent_destroys_its_popup_chain_without_a_double_free`
    /// is what proves the order end to end, per contract §2.4.
    ///
    /// Idempotent, and safe to call from a handler: an already-dismissed chain
    /// is a lookup miss inside the library, and the model rows are pruned by
    /// the `popup_destroyed` events this queues (the library defers a handler
    /// callback raised from inside a handler rather than re-entering).
    fn dismiss_popups_of_hidden_roots(&mut self) {
        let active = self.window_manager.active_workspace();
        for root in self.popup_roots() {
            let PopupRoot::Window(id) = root else {
                continue;
            };
            let visible = self
                .window_manager
                .get(id)
                .is_some_and(|w| w.mapped && !w.minimized && w.workspace == active);
            if visible {
                continue;
            }
            // Shallow-first over the chain: the first call takes the whole
            // subtree under it, and the rest are misses. Iterating the chain
            // rather than dismissing only its head is what covers a root with
            // more than one chain hanging off it.
            for popup in self.popup_chain(root) {
                self.popups_dismissed += self.wayland.dismiss_popup(popup);
            }
        }
    }

    /// Every distinct chain root with at least one live popup, in a stable
    /// order (by the lowest `sequence` in each chain) so a sweep over them is
    /// deterministic.
    fn popup_roots(&self) -> Vec<PopupRoot> {
        let mut seen: Vec<(u64, PopupRoot)> = Vec::new();
        for entry in self.popups.values() {
            match seen.iter_mut().find(|(_, root)| *root == entry.root) {
                Some((sequence, _)) => *sequence = (*sequence).min(entry.sequence),
                None => seen.push((entry.sequence, entry.root)),
            }
        }
        seen.sort_unstable_by_key(|(sequence, _)| *sequence);
        seen.into_iter().map(|(_, root)| root).collect()
    }

    /// Translate the library's `PopupParent` into the model's `PopupHost`.
    /// `None` when the parent is not something this compositor models.
    fn popup_host_for(&self, parent: wlr::PopupParent) -> Option<PopupHost> {
        match parent {
            wlr::PopupParent::Toplevel(id) => self
                .wayland
                .window_for(crate::wayland::ToplevelKey::new(id))
                .map(PopupHost::Window),
            wlr::PopupParent::Layer(id) => self
                .layers
                .contains_key(&id)
                .then_some(PopupHost::Layer(id)),
            wlr::PopupParent::Popup(id) => {
                let key = crate::wayland::PopupKey::new(id);
                self.popups
                    .contains_key(&key)
                    .then_some(PopupHost::Popup(key))
            }
        }
    }

    /// Test-only shim: drive `ToplevelHandler::popup_destroyed` from a
    /// `PopupKey` without the caller needing to unwrap the library id.
    #[cfg(test)]
    fn popup_destroyed_for_test(&mut self, popup: crate::wayland::PopupKey) {
        wlr::ToplevelHandler::popup_destroyed(self, popup.0);
    }

    /// Choose `id`'s layer surface's size and position for its output box
    /// (the placement rule from task 20's brief) and answer with
    /// `configure_layer_surface` + `set_layer_surface_position`.
    ///
    /// A no-op, panic-free, if the entry or its output has vanished (a
    /// commit racing a hotplug-removed output, or the `NO_OUTPUT`
    /// sentinel -- see [`LayerEntry::output`]'s doc), no runtime is
    /// attached (every unit test in this file), or the computed placement
    /// is unchanged from [`LayerEntry::last_configured`] -- see that
    /// field's own doc (review finding Minor-1): this makes the method
    /// safe to call unconditionally, which `arrange_layers` now does for
    /// every mapped panel on every pass.
    pub fn configure_layer(&mut self, id: wlr::LayerSurfaceId) {
        let Some(placement) = self.compute_layer_placement(id) else {
            return;
        };
        let (w, h, x, y) = placement;
        // Minor-1's storm guard: unchanged since the last time this was
        // computed is a no-op. `None` (never computed before) never
        // matches, so a surface's first `configure_layer` -- from
        // `new_layer_surface` or its own first commit -- always goes out;
        // the mandatory-configure contract is unaffected.
        if self
            .layers
            .get(&id)
            .is_some_and(|e| e.last_configured == Some(placement))
        {
            return;
        }
        // Recorded before the runtime-gated send below, not after: this
        // is what `configure_layer` computed and is *treating* as current
        // regardless of whether a runtime happened to be attached to
        // actually put it on the wire (every unit test in this file has
        // none). Production always has one attached by the time any of
        // this crate's handlers run, so the gap that would open --
        // recording a placement this method never actually sent -- cannot
        // happen outside a test.
        if let Some(entry) = self.layers.get_mut(&id) {
            entry.last_configured = Some(placement);
        }
        let Some(runtime) = self.wayland.runtime() else {
            return;
        };
        runtime.configure_layer_surface(id, w, h);
        if !self.hidden_bars.contains(&id) {
            runtime.set_layer_surface_position(id, x, y);
        }
    }

    /// The bars to hide, as far as `behavior.hide_bar_on_fullscreen` says so: those on
    /// an output where the topmost window is fullscreen, or is a dialog of an X11 window
    /// there that is.
    ///
    /// A dialog of a Wayland window brings the bar back, as wlr does not say which
    /// window it belongs to. So does that of an X11 window which names its window only
    /// once it is mapped, until something else changes, as wlr does not tell of that.
    ///
    /// A bar is a surface of the top layer that windows make room for. So
    /// neither a notification nor a menu is one, and whatever is on the overlay
    /// layer stays over everything.
    fn bars_to_hide(&self) -> HashSet<wlr::LayerSurfaceId> {
        if !self.config.behavior.hide_bar_on_fullscreen {
            return HashSet::new();
        }
        let mut covered: HashMap<u32, bool> = HashMap::new();
        for window in self.window_manager.painted_windows() {
            if let Some(output) = self.output_for_window(window.geometry) {
                covered
                    .entry(output)
                    .or_insert_with(|| self.is_of_fullscreen(window, output));
            }
        }
        self.layers
            .iter()
            .filter(|(_, e)| e.mapped && e.layer == wlr::Layer::Top && e.exclusive > 0)
            .filter(|(_, e)| covered.get(&e.output) == Some(&true))
            .map(|(&id, _)| id)
            .collect()
    }

    /// Whether `window`, or an X11 window that it is a dialog of, over however many
    /// others, [covers](Self::covers) `output`.
    fn is_of_fullscreen(&self, window: &crate::window::Window, output: u32) -> bool {
        // As deep as anyone nests them: clients may name each other as parents.
        const DEEPEST: usize = 8;
        if self.covers(window, output) {
            return true;
        }
        let Some(runtime) = self.wayland.runtime() else {
            return false;
        };
        let mut x11 = self.xwayland_windows.iter();
        let surface = x11.find(|(_, id)| **id == window.id).map(|(id, _)| *id);
        // One in between need not be a window that is managed here.
        std::iter::successors(surface, |id| runtime.xwayland_surface_parent(*id))
            .take(DEEPEST)
            .filter_map(|id| self.window_manager.get(*self.xwayland_windows.get(&id)?))
            .any(|window| self.covers(window, output))
    }

    /// Whether `window` is fullscreen on `output`, and to be seen.
    fn covers(&self, window: &crate::window::Window, output: u32) -> bool {
        window.fullscreen
            && self.window_manager.is_visible(window)
            && self.output_for_window(window.geometry) == Some(output)
    }

    /// Hide and show the bars after whatever has changed.
    ///
    /// A hidden one is put where there is no output, which takes the pointer off
    /// it too and stops its frames. It keeps its room, so that no window is laid
    /// out anew for it.
    fn sync_hidden_bars(&mut self) {
        let hide = self.bars_to_hide();
        if hide == self.hidden_bars {
            return;
        }
        let changed: Vec<_> = hide
            .symmetric_difference(&self.hidden_bars)
            .copied()
            .collect();
        self.hidden_bars = hide;
        for id in changed {
            let hidden = self.hidden_bars.contains(&id);
            let placed = self.layers.get(&id).and_then(|e| e.last_configured);
            if let (Some((_, _, x, y)), Some(rt)) = (placed, self.wayland.runtime()) {
                let (x, y) = if hidden { NOWHERE } else { (x, y) };
                rt.set_layer_surface_position(id, x, y);
            }
            if hidden {
                // Its menus went with it, and may hold the keyboard.
                for popup in self.popup_chain(PopupRoot::Layer(id)) {
                    self.popups_dismissed += self.wayland.dismiss_popup(popup);
                }
            }
        }
    }

    /// Re-home every [`LayerEntry`] whose `output` no longer names a live
    /// output (the [`NO_OUTPUT`] sentinel, or an index a since-removed
    /// output left behind) onto a surviving one -- the layer analogue of
    /// [`Self::settle_windows`] -- this
    /// scans every entry rather than only the ones a specific removed
    /// output owned, so the same sweep also recovers a surface that had
    /// no output *at all* when it was announced (review finding M5) the
    /// moment any output exists.
    ///
    /// Re-resolution is per-entry (task 8, M2): each orphaned entry's own
    /// last-configured placement's frame center is tested against every
    /// surviving output's box, falling back to the lowest surviving index
    /// only when the entry has no placement yet (`last_configured: None`)
    /// or its center hits none of them -- not a single
    /// `output_for_pointer`-derived survivor applied to the whole batch,
    /// which let an unrelated commit's pointer position decide where every
    /// orphaned surface (however placed) landed.
    ///
    /// A no-op, correctly, when no output exists at all: every entry's
    /// resolution falls through to the lowest-index fallback, which itself
    /// yields nothing, and every orphaned entry is left exactly where it
    /// was for the next call (the next `new_output`) to try again --
    /// which is what makes the "no output at all when announced" case
    /// self-heal instead of hanging its client forever (review finding
    /// M5).
    ///
    /// Called from both `OutputHandler::new_output` (a fresh or returning
    /// output may be exactly what an orphaned entry was waiting for) and
    /// `OutputHandler::destroyed` (an entry the dying output owned needs
    /// somewhere else to go right away, not just whenever the next output
    /// happens to appear).
    fn resolve_orphaned_layers(&mut self) {
        let orphaned: Vec<wlr::LayerSurfaceId> = self
            .layers
            .iter()
            .filter(|(id, entry)| {
                !self.outputs.contains_key(&entry.output) || self.home_of_layer(id).is_some()
            })
            .map(|(&id, _)| id)
            .collect();
        if orphaned.is_empty() {
            return;
        }
        // M2/M5: cloned once, not re-borrowed per entry -- `set_layer_surface_output`
        // below runs inside the loop, alongside a mutable borrow of
        // `self.layers`, which a live `&wlr::Runtime` borrowed from
        // `self.wayland` would conflict with. `Runtime` is cheap to clone
        // (an `Rc`-shaped handle), the same pattern `OutputHandler::new_output`
        // already uses ahead of its own per-output mutations.
        let runtime = self.wayland.runtime().cloned();
        for id in &orphaned {
            // Each entry re-homes to the output its own last-known
            // placement's frame center actually sits over (mirrors
            // `followed`'s per-window containment test) --
            // *not* a single pointer-derived survivor for the whole batch
            // (M2: an unrelated panel commit elsewhere no longer decides
            // where a status bar on a hot-removed display ends up). A
            // surface with no placement yet (`last_configured: None`,
            // never configured) falls back to the lowest surviving index,
            // same as `followed`'s own fallback.
            let geometry =
                self.layers
                    .get(id)
                    .and_then(|e| e.last_configured)
                    .map(|(w, h, x, y)| Rectangle {
                        x,
                        y,
                        width: w as i32,
                        height: h as i32,
                    });
            let hit = geometry.and_then(|g| {
                let cx = g.x + g.width / 2;
                let cy = g.y + g.height / 2;
                self.outputs
                    .iter()
                    .find(|(_, out)| out.geometry.contains(cx, cy))
                    .map(|(&idx, _)| idx)
            });
            let home = self.home_of_layer(id);
            if home.is_some() {
                self.layer_homes.remove(id);
            }
            let survivor = home.or(hit).or_else(|| self.outputs.keys().min().copied());
            let Some(survivor) = survivor else {
                continue;
            };
            if let Some(entry) = self.layers.get_mut(id) {
                entry.output = survivor;
            }
            if let Some(rt) = &runtime
                && let Some(output_id) = self.wlr_output_id_for(survivor)
            {
                rt.set_layer_surface_output(*id, output_id);
            }
            self.configure_layer(*id);
        }
        self.arrange_layers();
    }

    /// The output that this surface had to leave, if it is back.
    fn home_of_layer(&self, id: &wlr::LayerSurfaceId) -> Option<u32> {
        let name = self.layer_homes.get(id).filter(|name| !name.is_empty())?;
        let mut outputs = self.outputs.iter();
        let (index, _) = outputs.find(|(_, output)| output.name == *name)?;
        Some(*index)
    }

    /// The live `wlr::OutputId` behind this crate's own `u32` index, the
    /// reverse of `output_ids`' own direction (`wlr::OutputId -> u32`) --
    /// needed wherever a consumer must call back into the runtime by
    /// output rather than by this crate's index, e.g.
    /// `set_layer_surface_output`. `None` if `index` names no live output
    /// (already removed, or never inserted -- the `NO_OUTPUT` sentinel,
    /// say). A linear scan over `output_ids`, which stays tiny (one entry
    /// per live output).
    fn wlr_output_id_for(&self, index: u32) -> Option<wlr::OutputId> {
        self.output_ids
            .iter()
            .find_map(|(&oid, &idx)| (idx == index).then_some(oid))
    }

    /// N9: react to `entry.interactive` changing on an already-mapped
    /// surface -- `layer_surface_commit`'s post-map counterpart to
    /// `layer_surface_mapped`'s at-map take-focus branch, which only ever
    /// runs once (at map) and so misses a surface that starts
    /// non-interactive and flips the flag on a later commit while already
    /// on screen (an auto-hide launcher's menu, say).
    ///
    /// Flipping to `true` while mapped and nothing else already holds
    /// layer focus (`layer_holds_keyboard_focus`, mirroring the guard
    /// `sync_seat_focus` itself reads) takes it: `layer_focus` is recorded
    /// success-gated on the actual grab, exactly like
    /// `layer_surface_mapped`'s own take-focus branch -- an unconditional
    /// record ahead of the runtime call (this method's first cut) is the
    /// J3/Important-1 split-brain class reopened: a legitimate
    /// `focus_layer_keyboard` miss (no seat, a stale id, a null surface,
    /// or wlroots' own surface-mapped flag disagreeing with
    /// `LayerEntry::mapped` at commit time) would leave `layer_focus`
    /// claiming a focus the seat never actually held, and
    /// `sync_seat_focus`'s guard would then refuse every toplevel the
    /// keyboard with no self-heal until this id unmapped, was destroyed,
    /// or flipped `interactive` back off. With no `wlr::Runtime` attached
    /// (every unit test in this file), the grab is treated as taken --
    /// gating on `focus_layer_keyboard`'s own `Option` unconditionally (as
    /// if a live runtime were always present) would make this
    /// unobservable outside a running compositor.
    ///
    /// Flipping to `false` while this surface held focus releases it and
    /// hands the seat back to whatever the model says is focused
    /// (`sync_seat_focus`), the same hand-back `layer_surface_unmapped`
    /// and `layer_surface_destroyed` already perform.
    fn sync_layer_interactive_focus(
        &mut self,
        id: wlr::LayerSurfaceId,
        was_interactive: bool,
        now_interactive: bool,
    ) {
        if now_interactive && !was_interactive {
            let mapped = self.layers.get(&id).is_some_and(|e| e.mapped);
            if !mapped || layer_holds_keyboard_focus(self.layer_focus, &self.layers) {
                return;
            }
            // Review finding HIGH (task 8 re-review): `layer_focus` used to
            // be recorded unconditionally, ahead of the runtime call --
            // when `focus_layer_keyboard` legitimately misses (no seat, a
            // stale id, a null surface, or wlroots' own surface-mapped
            // flag disagreeing with `LayerEntry::mapped` at commit time),
            // the seat's *real* keyboard focus never moved, but
            // `layer_focus` claimed it had. `layer_holds_keyboard_focus`
            // then reported `true` and `sync_seat_focus`'s guard refused
            // every toplevel the keyboard, with no self-heal until this id
            // unmapped, was destroyed, or flipped `interactive` back off
            // -- the same split-brain class J3/Important-1 already closed
            // for map/unmap, reopened here. Success-gated exactly like
            // `layer_surface_mapped`'s own take-focus branch: with no
            // runtime attached (every unit test in this file), `took` is
            // `true` so the bookkeeping stays observable without a live
            // `wlr::Runtime`; with one attached, only an actual grab
            // records the claim. Through the focus helper, so taking the
            // keyboard off a composing text input hides its overlay.
            if self.focus_new_layer(id).unwrap_or(true) {
                self.set_layer_focus(id);
            } else {
                // Finding 8, errors: mirrors `layer_surface_mapped`'s own
                // trace for the same failure -- a keyboard grab that
                // silently didn't take used to leave no clue why a
                // post-map-interactive panel never got input.
                tracing::debug!(
                    ?id,
                    "layer surface became interactive after map but did not take keyboard focus"
                );
            }
        } else if !now_interactive && was_interactive && self.layer_focus == Some(id) {
            self.layer_focus = None;
            self.sync_seat_focus();
        }
    }

    /// Have the windows of `output`, which is no more, go to another one as soon as the layout
    /// is settled and there is one.
    pub fn output_is_gone(&mut self, output: &OutputSurface) {
        let settled = output.settled.map(|(geometry, ..)| geometry);
        self.gone_outputs.push(settled.unwrap_or(output.geometry));
        for (id, entry) in &self.layers {
            if entry.output != NO_OUTPUT && !self.outputs.contains_key(&entry.output) {
                let home = self.layer_homes.entry(*id);
                home.or_insert_with(|| output.name.clone());
            }
        }
    }

    /// Have the windows follow their outputs, once any of those is another one than when this
    /// was last done.
    ///
    /// A window belongs to the output that its center is on, or else to the one that shows most of
    /// it, or that is nearest. It keeps its place on it wherever that goes, or on the first one if
    /// it is gone. If that is smaller, or the title bar would be
    /// out of reach, it is brought in. One that is maximized, snapped or fullscreen is laid out
    /// anew, and what it goes back to follows like any other window.
    fn settle_windows(&mut self) {
        let gap = self.config.appearance.snap_gap;
        let is_settled = |o: &OutputSurface| o.settled == Some((o.geometry, o.usable, gap));
        let all_settled = self.gone_outputs.is_empty() && self.outputs.values().all(is_settled);
        if self.outputs.is_empty() || all_settled {
            return;
        }
        self.cancel_grab();
        let ids: Vec<WindowId> = self.window_manager.windows().map(|w| w.id).collect();
        let before = ids
            .iter()
            .filter_map(|id| Some((*id, self.window_manager.get(*id)?.geometry)));
        let before: HashMap<WindowId, Rectangle> = before.collect();
        let mut window_outputs = HashMap::new();
        for id in ids {
            let (Some(w), Some(below)) = (self.window_manager.get(id), self.placement(id)) else {
                continue;
            };
            let (shown, is_maximized, is_fullscreen) = (w.geometry, w.maximized, w.fullscreen);
            let floating = self.floating.get(&id).copied();
            let was_on = self.window_outputs.get(&id).copied();
            let Some((on, moved)) = self.followed(below, was_on) else {
                continue;
            };
            window_outputs.insert(id, on);
            let output = &self.outputs[&on];
            let place = match floating.map(|floating| floating.snapped) {
                None if !is_maximized => moved,
                // Its client may draw it smaller than its zone. That is no reason to ask again.
                _ if is_settled(output) && moved == below => below,
                Some(Some(zone)) => layout::snapped_geometry(output.usable, zone, gap),
                _ => layout::maximized_geometry(output.usable, gap),
            };
            if place != below {
                self.place(id, place);
            }
            if is_fullscreen && let Some((on, _)) = self.followed(shown, was_on) {
                let output = self.outputs[&on].geometry;
                if output != shown {
                    self.window_manager.set_geometry(id, output);
                }
            }
            if let Some(floating) = floating
                && let Some((_, geometry)) = self.followed(floating.geometry, was_on)
            {
                self.floating.insert(
                    id,
                    Floating {
                        geometry,
                        ..floating
                    },
                );
            }
            if self.window_manager.get(id).map(|w| w.geometry) != Some(shown) {
                self.sync_window_to_scene(id);
            }
        }
        self.window_outputs = window_outputs;
        self.move_x11_popups(&before);
        self.gone_outputs.clear();
        for output in self.outputs.values_mut() {
            output.settled = Some((output.geometry, output.usable, gap));
        }
        self.emit_pending();
    }

    /// How large the X11 menu at `was` is now: such a window may resize itself, and `wlr` tells
    /// neither that nor how large it is. But it knows what is drawn. `None` if there are several
    /// at that place, and it cannot be told which is this one.
    fn drawn_size(runtime: &wlr::Runtime, was: Rectangle) -> Option<(i32, i32)> {
        let mut drawn = Vec::new();
        // The band itself is hidden while the session is locked, and wlroots goes through nothing
        // that is hidden. What is in it is not.
        let band = runtime.band_node(wlr::Band::Top);
        let trees = band.and_then(|band| runtime.node_children(band));
        for tree in trees.unwrap_or_default() {
            runtime.for_each_buffer(tree, |node, x, y| {
                if (x, y) == (was.x, was.y) {
                    drawn.push(node);
                }
            });
        }
        let size = |node: wlr::NodeId| {
            runtime.with_node(node, |node| node.try_as_buffer()?.dest_size())?
        };
        let mut sizes: Vec<(i32, i32)> = drawn.into_iter().filter_map(size).collect();
        sizes.dedup();
        let known = (was.width, was.height);
        if sizes.is_empty() || sizes.contains(&known) {
            return Some(known);
        }
        sizes.pop().filter(|_| sizes.is_empty())
    }

    /// Have the menus of X11 windows go along with these, which were where they are in `before`.
    /// One that does not say whose it is goes along with its output. One whose size is not known
    /// stays: it can only be moved by giving it a size as well.
    fn move_x11_popups(&mut self, before: &HashMap<WindowId, Rectangle>) {
        let Some(runtime) = self.wayland.runtime().cloned() else {
            return;
        };
        let window_of = |popup: wlr::XwaylandSurfaceId| {
            // A menu of a menu is the window's as well.
            let above = |sid: &_| runtime.xwayland_surface_parent(*sid);
            std::iter::successors(above(&popup), above)
                .take(1 + self.override_redirect.len())
                .find_map(|sid| self.xwayland_windows.get(&sid))
        };
        let place = |popup: wlr::XwaylandSurfaceId, was: Rectangle| {
            let window = window_of(popup).and_then(|id| {
                let is = self.window_manager.get(*id)?.geometry;
                Some((is, before.get(id)?))
            });
            match window {
                Some((is, before)) => Some(Rectangle {
                    x: was.x + is.x - before.x,
                    y: was.y + is.y - before.y,
                    ..was
                }),
                None => {
                    let (on, on_was) = self.output_of(was, None)?;
                    let is = self.outputs[&on].geometry;
                    let (x, y) = (was.x + is.x - on_was.x, was.y + is.y - on_was.y);
                    let is_smaller = is.width < on_was.width || is.height < on_was.height;
                    let (x, y) = match is_smaller {
                        true => Self::clamp_top_left(x, y, was.width, was.height, is),
                        false => (x, y),
                    };
                    Some(Rectangle { x, y, ..was })
                }
            }
        };
        let popups = self.override_redirect.iter();
        let places = popups.filter_map(|(sid, popup)| {
            let (width, height) = Self::drawn_size(&runtime, popup.geometry)?;
            let was = Rectangle {
                width,
                height,
                ..popup.geometry
            };
            let is = place(*sid, was)?;
            Some((*sid, is, (is.x, is.y) != (was.x, was.y)))
        });
        let places: Vec<_> = places.collect();
        for (sid, is, is_moved) in places {
            let Some(popup) = self.override_redirect.get_mut(&sid).filter(|_| is_moved) else {
                continue;
            };
            popup.geometry = is;
            runtime.set_xwayland_surface_position(sid, is.x, is.y);
            let (x, y, width, height) = (is.x, is.y, is.width, is.height);
            runtime.configure_xwayland_surface(
                sid,
                wlr::Box2D {
                    x,
                    y,
                    width,
                    height,
                },
            );
        }
    }

    /// The output that a window at `frame` belongs to, which `was_on` that one if it is there yet,
    /// and where that was when the window was placed.
    fn output_of(&self, frame: Rectangle, was_on: Option<u32>) -> Option<(u32, Rectangle)> {
        let first = *self.outputs.keys().min()?;
        // Where they were when the window was placed. One that was not there yet does not count,
        // unless there is no other.
        let there = self.outputs.iter().map(|(on, output)| {
            let settled = output.settled.map(|(geometry, ..)| geometry);
            let kind = if settled.is_some() { 0 } else { 2 };
            (kind, *on, settled.unwrap_or(output.geometry))
        });
        let gone = self.gone_outputs.iter().map(|was| (1, first, *was));
        let (_, on, was) = there.chain(gone).min_by_key(|(kind, on, was)| {
            let is_new = *kind == 2;
            (
                is_new,
                remoteness(frame, *was),
                *kind,
                Some(*on) != was_on,
                *on,
            )
        })?;
        Some((on, was))
    }

    /// The output that a window at `frame` belongs to, as [`Self::output_of`] has it, and where
    /// it is on it now.
    fn followed(&self, frame: Rectangle, was_on: Option<u32>) -> Option<(u32, Rectangle)> {
        let (on, was) = self.output_of(frame, was_on)?;
        let OutputSurface {
            geometry: is,
            usable,
            ..
        } = self.outputs[&on];
        let (x, y) = (frame.x + is.x - was.x, frame.y + is.y - was.y);
        let place = Rectangle { x, y, ..frame };
        let is_smaller = is.width < was.width || is.height < was.height;
        if !is_smaller && self.is_in_reach(place) {
            return Some((on, place));
        }
        let (x, y) = Self::clamp_top_left(x, y, frame.width, frame.height, usable);
        Some((on, Rectangle { x, y, ..frame }))
    }

    /// Whether enough of the title bar of a window at `frame` is where the pointer gets to it.
    fn is_in_reach(&self, frame: Rectangle) -> bool {
        let bar = crate::decoration::title_bar_rect(frame);
        self.outputs.values().map(|o| o.usable).any(|on| {
            let shows = (bar.x + bar.width).min(on.x + on.width) - bar.x.max(on.x);
            let is_beside = shows < bar.width.min(2 * bar.height);
            !is_beside && bar.y >= on.y && bar.y + bar.height <= on.y + on.height
        })
    }

    /// Drain `window_manager.pending_events` onto `dbus_tx`. Must be called
    /// after every mutation of `window_manager` so subscribers observe it.
    ///
    /// Each event goes out as a `SeqEvent` carrying the `seq` its mutation
    /// produced (review finding I2); `apply_reloaded_config` pushes
    /// `apply_config`'s events through `WindowManager::push_event` for the
    /// same reason, so there is exactly one queue and one counter.
    ///
    /// Whatever has changed the windows ends here, so the bars follow them
    /// from here as well.
    pub fn emit_pending(&mut self) {
        self.sync_hidden_bars();
        for ev in self.window_manager.pending_events.drain(..) {
            let _ = self.dbus_tx.send(ev);
        }
    }

    /// Queue an event for the next `emit_pending()` drain without it having
    /// come from a `window_manager` mutation (e.g. `AltTabState`, which is
    /// driven by `alt_tab`, not `window_manager`).
    ///
    /// Task 11 re-review #4: this used to push straight onto
    /// `pending_events`, bypassing `WindowManager::bump()` -- every
    /// `AltTabState` went out without ever advancing `seq`, so
    /// `snapshot().seq` couldn't be used to detect that an alt-tab change
    /// had happened. Routed through `note_event()` (which bumps then
    /// returns the same `pending_events` vec) so it participates in the
    /// same sequence counter as every other event.
    pub fn emit(&mut self, ev: Event) {
        self.window_manager.push_event(ev);
    }

    // --- Model <-> Wayland reconciliation (review finding C1) ---
    //
    // Before this, `new_toplevel`'s `map_element(window, (0, 0), false)` was
    // the only call that ever positioned anything in the `Space`, and no
    // `send_configure`/`send_close` existed anywhere in the tree: every
    // client rendered at (0,0), was never told its size, and never learned
    // it had been asked to close, fullscreen, or maximize. The model, the
    // D-Bus surface, and the tests were all self-consistent -- it was the
    // model -> Wayland edge that was missing, and no single task owned it.
    //
    // The whole edge is these three functions plus their call sites: every
    // geometry/state mutation ends in `sync_window_to_scene`, every
    // workspace/visibility change ends in `sync_scene`, and every close goes
    // through `request_close`.

    /// Push model window `id`'s geometry, visibility, and xdg state out to its
    /// client: position its scene node at the model's position, hide it when
    /// the window isn't on the active workspace (review finding I1), and
    /// configure the toplevel with the model's size plus the
    /// maximized/fullscreen/activated states.
    ///
    /// Call this at the tail of *every* geometry or state mutation. A window
    /// with no backing client is a silent no-op.
    ///
    /// Coordinate spaces (re-review minor 3, carried over verbatim from the
    /// smithay implementation because the invariant is unchanged): the model
    /// (`window.rs`, `window_at`, `decoration::hit_test`, drag offsets) is in
    /// *frame* space; the scene node's position and the staged size are in
    /// *content* space -- for an SSD window they differ by `TITLE_BAR_HEIGHT`.
    /// Any consumer of scene coordinates (pointer hit-testing into client
    /// surfaces, above all) must convert with `decoration::content_rect`,
    /// never compare the two spaces directly.
    ///
    /// Note (re-review minor 4): the early return means the trailing
    /// `sync_seat_focus` only runs for windows that still have a client.
    /// Focus-clearing on removal paths must not rely on this tail --
    /// `forget_window` calls `sync_focus_change(None)` explicitly for exactly
    /// that reason.
    pub fn sync_window_to_scene(&mut self, id: WindowId) {
        self.end_stale_grab();
        // While the session is locked, the crate already refuses normal
        // toplevel focus and routes input to lock surfaces only (see
        // `session_locked`'s doc); suspend this model's own layout/focus
        // reconciliation entirely rather than race that refusal.
        if self.session_locked {
            return;
        }
        if !self.wayland.is_backed(id) {
            return;
        }
        let Some(w) = self.window_manager.get(id) else {
            // The model window is gone but the client is still here (a close
            // that raced the client's destroy): hide it and drop the binding
            // rather than showing a window nothing tracks.
            self.wayland.set_visible(id, false);
            self.wayland.forget(id);
            // The other teardown path that bypasses `forget_window`
            // (review finding M1): the row vanished without going through
            // it, so the raster it left behind has to be collected here.
            self.title_rasters.remove(&id);
            self.size_limits.remove(&id);
            self.resized.remove(&id);
            self.title_icons.forget_window(id);
            if self.ssd_hover.is_some_and(|(hid, _)| hid == id) {
                self.ssd_hover = None;
            }
            if self.ssd_press.is_some_and(|(hid, _)| hid == id) {
                self.ssd_press = None;
            }
            return;
        };
        let (geo, fullscreen, maximized, focused) =
            (self.shown_geometry(w), w.fullscreen, w.maximized, w.focused);
        let (minimized, mapped) = (w.minimized, w.mapped);
        let visible = self.window_manager.is_visible(w);
        // Re-review finding New-4: the model's geometry is the *frame*; an
        // SSD window's client owns only the band below the title bar.
        let ssd = crate::decoration::has_ssd(&w.app_id, w.client_decorations_requested, fullscreen);
        let content = crate::decoration::content_rect(geo, ssd);
        self.sync_decoration(id);

        self.wayland.set_visible(id, visible);
        if !mapped {
            // Its client took it off the screen and need not have told us it
            // wants it back: wlroots aborts on a configure until it has.
            // `initial_commit` and `mapped` catch up then.
            self.sync_seat_focus();
            return;
        }
        // Reflect the minimized flag to the client (X11 `_NET_WM_STATE_HIDDEN`;
        // a no-op for xdg, whose hide is carried entirely by `set_visible`), so
        // a WM-initiated minimize is observable to an X11 app, not just a scene
        // hide the client never learns about.
        self.wayland.set_minimized(id, minimized);
        if visible {
            self.wayland.set_position(id, content.x, content.y);
            // Ledger item 28 / recommendation 4: `behavior.raise_on_focus`
            // decides whether a focus change alone may restack. With it off a
            // focused window is still activated and configured, it just keeps
            // its place in the stack.
            //
            // LEDGER DECISION (task 8): the pre-port smithay code also raised
            // on *any* geometry change, with no `raise_on_focus` check at
            // all -- `Space::map_element` was both the move and the raise in
            // one call, so every move restacked whether or not the mover was
            // the focused window. That does not return here. It was an
            // artifact of `map_element`'s API shape, not a documented
            // behavior the seam owes: a pure move not restacking is the
            // better floating-WM behavior, and it is what `raise_on_focus`'s
            // own name promises -- a knob that says "raise on focus," not
            // "raise on focus or move." Reintroducing moved-implies-raise
            // would make the knob lie for drag-move, which is by far the most
            // common source of geometry changes.
            if focused && self.config.behavior.raise_on_focus {
                self.raise(id);
                self.sync_hidden_bars();
            }
        }
        self.wayland
            .configure(id, content, focused && visible, maximized, fullscreen);

        // Keyboard focus is the other half of "focus reached the client".
        self.sync_seat_focus();

        // A window that moved or resized moved its popups' constraint box
        // with it. Reactive popups asked to be re-placed when that happens;
        // the rest are left where the client put them.
        self.reconstrain_popups(PopupRoot::Window(id));
    }

    /// Paint (or hide) the title bar of `id`, and nothing else: the client is
    /// told nothing, and the focus stays where it is.
    fn sync_decoration(&mut self, id: WindowId) {
        let Some(w) = self.window_manager.get(id) else {
            return;
        };
        let (geo, fullscreen, maximized, focused) =
            (self.shown_geometry(w), w.fullscreen, w.maximized, w.focused);
        let visible = self.window_manager.is_visible(w);
        // Re-review finding New-4: the model's geometry is the *frame*; an
        // SSD window's client owns only the band below the title bar.
        let ssd = crate::decoration::has_ssd(&w.app_id, w.client_decorations_requested, fullscreen);
        let content = crate::decoration::content_rect(geo, ssd);

        // Review finding I2: paint (or hide) the SSD decoration. `geo`,
        // not `content` -- `title_bar_rect` is frame-space, same as
        // `content_rect`'s input, and the two are computed from the same
        // `geo` precisely so they can never disagree about where the band
        // ends and the client's content begins.
        let bar = crate::decoration::title_bar_rect(geo);
        let bar_color = crate::render::hex_to_rgba(&self.config.appearance.palette.background);
        let button_colors = self.button_colors();
        // Only rasterize for a window that will actually show a band: a CSD
        // or fullscreen window's title is never drawn, and shaping it would
        // be pure waste on the most common client kind there is.
        let decorated = ssd && visible;
        let grips = crate::decoration::grip_rects(geo, self.free_edges(id));
        let (gw, gh) = button_cell(bar);
        let button_fg = self.button_fg(id, focused);
        if decorated {
            let title = w.title.clone();
            self.ensure_title_raster(id, title, bar, focused);
            self.ensure_button_glyphs(gw, gh, button_fg, maximized);
        }
        let active_button = self.active_button(id);
        // Field-wise borrow so the seam can read the memos' pixels in place:
        // the alternative is cloning them into owned buffers on every sync
        // -- i.e. on every pointer motion of a drag -- to hand across a call
        // that, on a cache hit, will not even look at them (M2).
        let Self {
            wayland,
            title_rasters,
            button_glyph_cache,
            ..
        } = self;
        let title_px = decorated
            .then(|| title_rasters.get(&id))
            .flatten()
            .and_then(|entry| {
                entry
                    .pixels
                    .as_ref()
                    .map(|(width, height, pixels)| crate::wayland::TitleRaster {
                        width: *width,
                        height: *height,
                        generation: entry.generation,
                        pixels,
                    })
            });
        let button_glyph_px: [Option<crate::wayland::GlyphRaster<'_>>; 3] =
            std::array::from_fn(|i| {
                if !decorated {
                    return None;
                }
                let key = (button_icons(maximized)[i], gw, gh, button_fg[i]);
                let entry = button_glyph_cache.get(&key)?;
                Some(crate::wayland::GlyphRaster {
                    width: gw,
                    height: gh,
                    generation: entry.generation,
                    pixels: entry.pixels.as_ref()?,
                })
            });
        wayland.sync_ssd(
            id,
            ssd,
            visible,
            bar,
            content,
            bar_color,
            button_colors,
            title_px,
            button_glyph_px,
            active_button,
            grips,
        );
    }

    /// The edges by which the user can resize window `id`: none that its client draws itself, or
    /// that lie against the screen's, or that cannot move.
    fn free_edges(&self, id: WindowId) -> input::ResizeEdges {
        let Some(w) = self.window_manager.get(id) else {
            return input::ResizeEdges::default();
        };
        let ssd =
            crate::decoration::has_ssd(&w.app_id, w.client_decorations_requested, w.fullscreen);
        if !ssd || w.maximized {
            return input::ResizeEdges::default();
        }
        let all = input::ResizeEdges {
            top: true,
            bottom: true,
            left: true,
            right: true,
        };
        let zone = self.floating.get(&id).and_then(|it| it.snapped);
        let edges = zone.map_or(all, layout::SnapZone::free_edges);
        let limits = self.size_limits.get(&id).copied().unwrap_or_default();
        let (is_wide, is_high) = limits.is_fixed();
        input::ResizeEdges {
            top: edges.top && !is_high,
            bottom: edges.bottom && !is_high,
            left: edges.left && !is_wide,
            right: edges.right && !is_wide,
        }
    }

    /// The window that can be resized at `(x, y)`, and by which edges. What lies above its grip
    /// there wins: another window, the bar, a menu.
    fn grip_at(&self, x: f64, y: f64) -> Option<(WindowId, input::ResizeEdges)> {
        if self.session_locked {
            return None;
        }
        let point = (x.floor() as i32, y.floor() as i32);
        for w in self.window_manager.painted_windows() {
            let Rectangle {
                x: left,
                y: top,
                width,
                height,
            } = w.geometry;
            let is_in =
                (left..left + width).contains(&point.0) && (top..top + height).contains(&point.1);
            if is_in {
                return None;
            }
            let free = self.free_edges(w.id);
            if let Some(edges) = crate::decoration::grip_at(w.geometry, free, point) {
                // The scene knows of all that is not a window, and of what a client draws outside
                // its own.
                let is_there = self.wayland.is_on_grip(w.id, x, y);
                return is_there.then_some((w.id, edges));
            }
        }
        None
    }

    /// Have the cursor say whether there is an edge to take where the pointer is.
    fn update_grip(&mut self, x: f64, y: f64) {
        let there = self.grip_at(x, y).map(|(_, edges)| edges);
        self.show_grip(there);
    }

    /// Have the cursor say that these edges are where the pointer is, if it can take them.
    fn show_grip(&mut self, there: Option<input::ResizeEdges>) {
        let is_held = !self.held_buttons.is_empty();
        let grip = if self.grip_shield.is_some() && self.resize.window_id().is_some() {
            self.grip
        } else if is_held || self.pointer_locked_for_focus() {
            None
        } else {
            there
        };
        if grip != self.grip {
            self.grip = grip;
            let shape = grip.map_or(wlr::CursorShape::Default, resize_cursor);
            self.apply_cursor_shape(shape);
        }
    }

    /// Have the cursor of an edge be there still after all else that this turn of the loop did:
    /// the window may be gone from below the pointer, and a client that the pointer leaves for
    /// the edge takes the cursor's shape with it.
    fn keep_grip_cursor(&mut self) {
        if self.grip.is_none() {
            return;
        }
        if let Some((x, y)) = self.pointer_at {
            self.update_grip(x, y);
        }
        let Some(shape) = self.grip.map(resize_cursor) else {
            return;
        };
        let runtime = self.wayland.runtime();
        if runtime.is_some_and(|rt| rt.cursor_shape() != Some(shape)) {
            self.apply_cursor_shape(shape);
        }
    }

    /// Begin to resize window `id` by `edges`, with the pointer at `pointer`.
    fn begin_grip_resize(
        &mut self,
        id: WindowId,
        edges: input::ResizeEdges,
        pointer: (i32, i32),
    ) -> Option<()> {
        self.focus_pressed_window(id)?;
        self.bring_forward(id);
        self.begin_resize(id, edges, pointer)?;
        self.grip = Some(edges);
        self.apply_cursor_shape(resize_cursor(edges));
        self.shield_clients();
        self.emit_pending();
        Some(())
    }

    fn begin_resize(
        &mut self,
        id: WindowId,
        edges: input::ResizeEdges,
        pointer: (i32, i32),
    ) -> Option<()> {
        let geometry = self.window_manager.get(id)?.geometry;
        self.resize.begin(id, edges, geometry, pointer);
        self.resize.set_limits(self.frame_limits(id));
        self.held = self.held_as_it_is(id);
        Some(())
    }

    /// What the client of window `id` allows for the frame.
    fn frame_limits(&self, id: WindowId) -> input::SizeLimits {
        let limits = self.size_limits.get(&id).copied().unwrap_or_default();
        let ssd = self.window_manager.get(id).is_some_and(|w| {
            crate::decoration::has_ssd(&w.app_id, w.client_decorations_requested, w.fullscreen)
        });
        let bar = if ssd {
            crate::decoration::TITLE_BAR_HEIGHT
        } else {
            0
        };
        let with_bar = |(width, height): (i32, i32)| {
            let height = if height > 0 {
                height.saturating_add(bar)
            } else {
                0
            };
            (width, height)
        };
        input::SizeLimits {
            min: with_bar(limits.min),
            max: with_bar(limits.max),
        }
    }

    /// Take note of what the client of window `id` allows, which decides on its grips.
    fn note_size_limits(&mut self, id: WindowId, state: wlr::ToplevelState) {
        let limits = input::SizeLimits {
            min: (state.min_width, state.min_height),
            max: (state.max_width, state.max_height),
        };
        let before = self.size_limits.insert(id, limits).unwrap_or_default();
        if before.is_fixed() != limits.is_fixed() && !self.session_locked {
            self.sync_decoration(id);
        }
    }

    fn shield_clients(&mut self) {
        let Some(runtime) = self.wayland.runtime().cloned() else {
            return;
        };
        let all = self.outputs.values().map(|output| output.geometry);
        let Some(all) = all.reduce(|a, b| {
            let (x, y) = (a.x.min(b.x), a.y.min(b.y));
            Rectangle {
                x,
                y,
                width: (a.x + a.width).max(b.x + b.width) - x,
                height: (a.y + a.height).max(b.y + b.height) - y,
            }
        }) else {
            return;
        };
        self.drop_grip_shield();
        let band = wlr::Band::Overlay;
        if let Ok(rect) = runtime.add_rect_in_band(band, all.width, all.height, [0.0; 4]) {
            runtime.set_rect_position(rect, all.x, all.y);
            self.grip_shield = Some(rect);
        }
    }

    fn drop_grip_shield(&mut self) {
        if let (Some(rect), Some(runtime)) = (self.grip_shield.take(), self.wayland.runtime()) {
            runtime.remove_rect(rect);
        }
    }

    /// The three title-bar button colors, in `decoration::button_rects`'
    /// order: minimize, maximize, close.
    ///
    /// Close is the palette's accent -- it is the destructive one and the
    /// one a user aims at without looking. The other two are the foreground
    /// color at 40% alpha, which reads as a subdued chip against the band
    /// whatever the palette is, without inventing two more color names the
    /// config has no field for.
    ///
    /// Premultiplied, like every other color that reaches a scene node: the
    /// wlroots scene graph composites premultiplied alpha, so scaling only
    /// the alpha channel and leaving RGB at full strength would paint the
    /// chips brighter than opaque foreground rather than fainter.
    fn button_colors(&self) -> [[f32; 4]; 3] {
        let fg = crate::render::hex_to_rgba(&self.config.appearance.palette.foreground);
        let accent = crate::render::hex_to_rgba(&self.config.appearance.palette.accent);
        let chip = premultiply(fg, 0.4);
        [chip, chip, accent]
    }

    /// Whichever button window `id` currently shows pressed, or failing that
    /// hovered -- a press implies the pointer is over that same button, so it
    /// always takes precedence when both happen to be set.
    fn active_button(&self, id: WindowId) -> Option<(usize, crate::wayland::ButtonState)> {
        let of = |button: Option<(WindowId, usize)>| {
            button.filter(|(hid, _)| *hid == id).map(|(_, index)| index)
        };
        let pressed = of(self.ssd_press).map(|at| (at, crate::wayland::ButtonState::Pressed));
        pressed.or_else(|| of(self.ssd_hover).map(|at| (at, crate::wayland::ButtonState::Hover)))
    }

    /// The colors of the button symbols of window `id`, in the buttons' order:
    /// the text's, but the close button's is one that shows on that button.
    fn button_fg(&self, id: WindowId, focused: bool) -> [[u8; 4]; 3] {
        let fg = self.title_fg(focused);
        let mut close = self.button_colors()[2];
        if let Some((2, state)) = self.active_button(id) {
            close = crate::wayland::shift_button_color(close, state);
        }
        // A pressed one lets the band through.
        let band = crate::render::hex_to_rgba(&self.config.appearance.palette.background);
        let button = std::array::from_fn(|i| close[i] + band[i] * (1.0 - close[3]));
        [fg, fg, legible_on(button, [fg, self.title_fg(true)])]
    }

    /// The color of a title bar's text and most of its button symbols.
    fn title_fg(&self, focused: bool) -> [u8; 4] {
        // Unfocused windows get the same text at 60% strength rather than a
        // second palette color: the config has one foreground, and dimming
        // it is the least surprising way to say "this window is not the
        // active one" in a title bar that is otherwise identical.
        //
        // Dimmed via `fg`'s alpha byte, not its RGB channels: `text::
        // rasterize_title` folds `fg[3]` back into the glyph coverage itself
        // (M3), so a reduced alpha here really does draw a translucent
        // glyph instead of the RGB-blend approximation M2 needed while that
        // premultiply ignored `fg[3]`.
        let palette = crate::render::hex_to_rgba(&self.config.appearance.palette.foreground);
        let to_u8 = |c: f32| (c.clamp(0.0, 1.0) * 255.0).round() as u8;
        let alpha = if focused { 255 } else { (255.0 * 0.6) as u8 };
        [
            to_u8(palette[0]),
            to_u8(palette[1]),
            to_u8(palette[2]),
            alpha,
        ]
    }

    /// Make sure window `id`'s memoized title raster matches `title`, the
    /// band `bar` and the focus state -- shaping only when one of those
    /// actually changed.
    ///
    /// Memoized through `title_rasters`: see that field's doc for why a drag
    /// must not re-shape (or re-upload) the same string sixty times a
    /// second, and why a negative result is cached too. The caller reads the
    /// pixels back out of the map rather than taking them from here, which
    /// is what keeps a cache hit free of any copy at all.
    ///
    /// The title node spans the band minus the three buttons, so a long
    /// title runs out of room before it runs under the close button rather
    /// than being drawn beneath it.
    fn ensure_title_raster(&mut self, id: WindowId, title: String, bar: Rectangle, focused: bool) {
        // Finding 3, security: cap the title before it becomes the cache
        // key, not just before it reaches `rasterize_title` -- otherwise
        // two distinct multi-kilobyte titles that agree on their first
        // `MAX_TITLE_BYTES` bytes would shape identically but still cache
        // (and compare) as different keys, defeating the point of capping.
        // `rasterize_title` caps again internally (its own contract, kept
        // independent of this caller), so this is belt and suspenders on
        // the same bound, not two different ones.
        let title = if title.len() > crate::text::MAX_TITLE_BYTES {
            crate::text::cap_title(&title).to_owned()
        } else {
            title
        };
        let width = (bar.width - 3 * crate::decoration::BUTTON_WIDTH).max(1);
        let height = bar.height.max(1);

        let fg = self.title_fg(focused);

        let icon = match self.window_manager.get(id) {
            Some(w) => self.title_icons.app_icon(id, &w.app_id, fg),
            None => crate::icons::Shown::Missing,
        };
        let key: TitleRasterKey = (title, icon, width, fg);
        if self
            .title_rasters
            .get(&id)
            .is_some_and(|entry| entry.key == key)
        {
            return;
        }

        self.fonts.get_or_init(|| {
            (
                cosmic_text::FontSystem::new(),
                cosmic_text::SwashCache::new(),
            )
        });
        // `get_mut` cannot miss after `get_or_init`; the `else` is the
        // panic-free spelling of that, not a case with any behavior of its
        // own.
        let Some((fonts, swash)) = self.fonts.get_mut() else {
            return;
        };
        // The text follows the icon at the inset the icon has from the edge,
        // one that is still to come included.
        let pad_x = if key.1 == crate::icons::Shown::Missing {
            TITLE_PAD_X
        } else {
            TITLE_PAD_X + crate::icons::ICON_PX + TITLE_PAD_X
        };
        let text = crate::text::rasterize_title(fonts, swash, &key.0, width, height, pad_x, fg);
        let pixels = match &key.1 {
            crate::icons::Shown::Icon(icon, _) => {
                // An untitled window still has its icon.
                let mut band =
                    text.unwrap_or_else(|| vec![0; (width as usize) * (height as usize) * 4]);
                let y = (height - crate::icons::ICON_PX) / 2;
                crate::icons::blit(&mut band, (width, height), icon, (TITLE_PAD_X, y));
                Some(band)
            }
            _ => text,
        }
        .map(|pixels| (width, height, pixels));
        // A fresh generation for fresh pixels: this is what tells the seam
        // its title node is out of date (M2). Bumped on a negative result
        // too -- "the title now shapes to nothing" is a change the seam has
        // to act on, by dropping the node.
        let generation = self.next_title_generation;
        self.next_title_generation += 1;
        self.title_rasters.insert(
            id,
            TitleRasterEntry {
                key,
                generation,
                pixels,
            },
        );
    }

    /// Make sure every symbol of a title bar's buttons has a `width x height`
    /// raster in its color of `fg` in `button_glyph_cache`, drawing only what
    /// is not there: the theme's icon centered in the cell, or the font glyph
    /// where the theme has none, or not yet.
    fn ensure_button_glyphs(&mut self, width: i32, height: i32, fg: [[u8; 4]; 3], maximized: bool) {
        let symbols = button_icons(maximized).into_iter().zip(BUTTON_GLYPHS);
        for ((name, glyph), fg) in symbols.zip(fg) {
            let key = (name, width, height, fg);
            let icon = self.title_icons.icon(name, fg);
            let serial = icon.serial();
            let known = self.button_glyph_cache.get(&key);
            if known.is_some_and(|entry| entry.icon == serial) {
                continue;
            }
            let pixels = if let crate::icons::Shown::Icon(icon, _) = icon {
                let mut cell = vec![0; (width as usize) * (height as usize) * 4];
                let px = crate::icons::ICON_PX;
                let corner = ((width - px) / 2, (height - px) / 2);
                crate::icons::blit(&mut cell, (width, height), &icon, corner);
                Some(cell)
            } else {
                self.fonts.get_or_init(|| {
                    (
                        cosmic_text::FontSystem::new(),
                        cosmic_text::SwashCache::new(),
                    )
                });
                // Same panic-free spelling as `ensure_title_raster`'s:
                // `get_mut` cannot miss right after `get_or_init`.
                let Some((fonts, swash)) = self.fonts.get_mut() else {
                    return;
                };
                crate::text::rasterize_glyph(fonts, swash, glyph, width, height, fg)
            };
            let generation = self.next_title_generation;
            self.next_title_generation += 1;
            let entry = ButtonGlyphEntry {
                icon: serial,
                generation,
                pixels,
            };
            self.button_glyph_cache.insert(key, entry);
        }
    }

    /// Take in the icons the worker has found since, and draw the title bars
    /// that show another now.
    pub fn drain_title_icons(&mut self) {
        // What is locked away is drawn when it comes back
        // (`session_lock_changed`).
        if !self.title_icons.drain() || self.session_locked {
            return;
        }
        // All of them before any is drawn: they share the button symbols.
        let visible = self.window_manager.visible_windows();
        let mut ids: Vec<WindowId> = visible.iter().map(|w| w.id).collect();
        ids.retain(|id| self.wayland.is_backed(*id) && self.title_bar_is_stale(*id));
        // Only the title bars: an icon is no reason to configure a client, to
        // move the focus or to restack anything.
        for id in ids {
            self.sync_decoration(id);
        }
    }

    /// Whether the title bar drawn for `id` shows an icon or a symbol that is
    /// no longer the one to show. Asks for those that are out of date.
    fn title_bar_is_stale(&mut self, id: WindowId) -> bool {
        let Some(w) = self.window_manager.get(id) else {
            return false;
        };
        let (app_id, maximized) = (w.app_id.clone(), w.maximized);
        let bar = crate::decoration::title_bar_rect(w.geometry);
        let fg = self.title_fg(w.focused);
        let button_fg = self.button_fg(id, w.focused);
        let Some(drawn) = self.title_rasters.get(&id) else {
            return false;
        };
        let icon = self.title_icons.app_icon(id, &app_id, fg);
        let (width, height) = button_cell(bar);
        let symbols = button_icons(maximized).into_iter().zip(button_fg);
        drawn.key.1 != icon
            || symbols.into_iter().any(|(name, fg)| {
                let icon = self.title_icons.icon(name, fg).serial();
                let drawn = self.button_glyph_cache.get(&(name, width, height, fg));
                drawn.is_none_or(|drawn| drawn.icon != icon)
            })
    }

    /// Wire the pipe [`crate::icons::TitleIcons`]' worker wakes the loop with.
    pub fn set_icon_wake(&mut self, write: std::os::unix::net::UnixStream, id: wlr::SourceId) {
        self.title_icons.set_wake(write);
        self.icon_wake_source = Some(id);
    }

    /// The active workspace's focused window id, if any. Callers capture this
    /// *before* a focus-changing mutation and hand it to `sync_focus_change`.
    fn focused_id(&self) -> Option<WindowId> {
        self.window_manager.focused_window().map(|w| w.id)
    }

    /// Point the seat's keyboard at whatever the model currently says is
    /// focused -- or at nothing, when it says nothing is.
    ///
    /// Re-review finding New-3: seat keyboard focus used to be set-only, so
    /// after the last window on a workspace was closed, minimized, or left
    /// behind by a workspace switch, the seat kept pointing at a surface the
    /// user could no longer see. Driving the target from the model -- not from
    /// whichever window a caller happens to be syncing -- makes this
    /// idempotent, which is why `sync_window_to_scene` can call it
    /// unconditionally. The library compares against the seat's current focus
    /// and does nothing when it already matches, so an ordinary geometry sync
    /// does not churn leave/enter pairs at the client.
    fn sync_seat_focus(&mut self) {
        // See `session_locked`'s doc: don't reassert toplevel/layer keyboard
        // focus the crate is already refusing while locked.
        if self.session_locked {
            return;
        }
        // Focus rule 1 (contract §2.2): while an explicit seat grab is up --
        // an xdg-popup grab, a drag-and-drop grab -- the seat's keyboard is
        // not the model's to route. wlroots would drop the enter, and a popup
        // chain's keyboard is `sync_popup_focus`'s business until
        // `restore_focus_after_popups` puts it back.
        if self.runtime_has_explicit_grab() {
            self.seat_sync_owed = true;
            return;
        }
        self.seat_sync_owed = false;
        let menu = self.menu_with_keyboard();
        // Review finding J3: this used to be unconditional, which meant
        // *any* `sync_window_to_scene`-driven resync -- a drag-motion
        // frame, a title change, a workspace switch, `arrange_layers`
        // itself -- silently reasserted the model's toplevel focus over
        // an interactive layer surface's, because the crate's seat model
        // has no separate "layer focus" slot: the next call to
        // `focus_toplevel_keyboard`/`clear_keyboard_focus` (which this
        // method's tail makes, via `wayland.keyboard_focus`) replaces
        // whatever `focus_layer_keyboard` last gave a layer surface. So a
        // keyboard-interactive panel lost the keyboard within one frame
        // of being given it. While `layer_focus` names a still-mapped
        // entry, this leaves the seat's real focus alone entirely; only
        // the paths that actually drop layer focus
        // (`layer_surface_unmapped`/`destroyed`, plus
        // `release_layer_focus` -- see re-review finding Important-1)
        // clear the field first, which is what lets a later call here
        // reach the toplevel branch again. `layer_holds_keyboard_focus`'s
        // own unit tests exercise this guard's exact logic directly;
        // there is no test that observes its effect on a real seat's
        // keyboard focus end-to-end, for a harness limitation documented
        // on `arrange_layers_leaves_layer_focus_alone_and_unmap_clears_it`
        // (this file's `mod tests`).
        // Put back rather than left alone, though: a lock or a popup may have
        // taken the keyboard in between, and this is how it returns.
        if let Some(id) = self.layer_focus
            && layer_holds_keyboard_focus(self.layer_focus, &self.layers)
            && menu.is_none()
            && !self.promoted_window_has_keyboard()
        {
            self.change_keyboard_focus(|rt| rt.focus_layer_keyboard(id));
            return;
        }
        // An override-redirect pop-up that took the keyboard (a keyboard-
        // navigable X11 menu) keeps it while mapped, for the same reason a
        // layer surface does: the crate's seat has one keyboard-focus slot, so
        // reasserting the model's toplevel focus here would yank the keyboard
        // out from under the menu within a frame. The top of the OR keyboard
        // stack is the current holder; the OR unmap/destroy/flip paths pop it
        // (handing the keyboard to the parent menu beneath, or, when the stack
        // empties, calling this so the model's focus is restored).
        if let Some(sid) = menu {
            self.change_keyboard_focus(|rt| rt.focus_xwayland_surface_keyboard(sid));
            return;
        }
        let focused = self
            .focused_id()
            .filter(|&id| self.window_manager.is_visible_id(id))
            .filter(|&id| self.wayland.is_backed(id));
        // Through the focus helper, not `keyboard_focus` directly: a focus
        // change away from a composing text input deactivates the IME with
        // no hook fired, and the overlay must hide with it.
        let key = self.wayland.focus_key(focused);
        self.change_keyboard_focus(|rt| crate::wayland::Wayland::apply_focus_key(rt, key));
    }

    /// Drop `layer_focus`, if held, so the next `sync_seat_focus` reaches
    /// its toplevel branch instead of being blocked by
    /// `layer_holds_keyboard_focus`'s guard.
    ///
    /// Re-review finding Important-1: round 1's `sync_seat_focus` guard
    /// closed the *passive* leak (`arrange_layers` and any other
    /// `sync_window_to_scene`-driven resync must never steal focus from a
    /// mapped interactive layer surface -- that must stay closed, and
    /// still is: nothing below calls this), but implemented only the
    /// guard's first clause. Missing was its second: *something* has to
    /// clear `layer_focus` when a toplevel focus is genuinely,
    /// user-, D-Bus-, or alt-tab-intentionally being asserted over it,
    /// or no toplevel can ever take the keyboard again once any
    /// interactive layer surface has ever mapped. Called at the top of
    /// every EXPLICIT toplevel-focus assertion -- `handle_pointer_press`
    /// (click-to-focus), `DbCommand::Focus`, and the `cycle:alt_tab`
    /// action's per-step focus -- each of which calls
    /// `sync_focus_change`/`sync_seat_focus` of its own accord shortly
    /// after, which is what actually pushes the toplevel focus out; this
    /// method itself makes no seat call; it only clears the field the
    /// guard reads.
    fn release_layer_focus(&mut self) {
        self.layer_focus = None;
    }

    /// Reconcile a focus transition all the way out to the clients.
    /// `previous` is what `focused_id()` returned *before* the model
    /// mutation; pass `None` when the previously focused window is already
    /// gone from the model (a close/destroy).
    ///
    /// Re-review findings New-1 and New-2. New-1: every focus path synced
    /// only the window that *gained* focus, so the one that lost it kept its
    /// `Activated` xdg state and its client went on rendering itself as the
    /// active window -- moving focus A -> B left two windows looking focused.
    /// New-2: when the focused toplevel was destroyed the model picked a
    /// successor (`forget_window` -> `focus_mru_in_workspace`) that was never
    /// synced, so the successor's client was never activated and never
    /// received seat keyboard focus -- the keyboard was dead until the user
    /// clicked something. Both are the same missing step: a focus change has
    /// two ends, and both have to be pushed.
    ///
    /// Wayland-side only: the model mutation that moved focus already emitted
    /// its own `WindowUpdated` events (`WindowManager::focus` emits for the
    /// window losing focus as well as the one gaining it), so nothing here
    /// emits.
    fn sync_focus_change(&mut self, previous: Option<WindowId>) {
        let current = self.focused_id();
        if let Some(prev) = previous.filter(|prev| Some(*prev) != current) {
            self.sync_window_to_scene(prev);
        }
        match current {
            Some(id) => self.sync_window_to_scene(id),
            // Nothing focused: `sync_window_to_scene` isn't reached at all,
            // so clear the seat here (New-3).
            None => self.sync_seat_focus(),
        }
    }

    /// Minimize or restore window `id`, handing focus to the workspace's MRU
    /// successor when the focused window is the one being minimized, then
    /// reconcile both ends of the transition out to the clients.
    ///
    /// Re-review Important 1: `DbCommand::Minimize` mutated the model and
    /// synced only `id`, bypassing the focus-transition path entirely --
    /// minimizing the focused window from the taskbar (the common entry
    /// point) left the model's focus on a now-invisible window, activated no
    /// successor, and `sync_seat_focus`'s visibility filter then cleared the
    /// seat: a dead keyboard with windows still on screen, New-2's symptom
    /// through a different door. The title-bar button already did this
    /// correctly; this is that arm's body, extracted so "minimize a window"
    /// has exactly one implementation, matching the maximize/fullscreen
    /// handlers' pattern.
    fn set_minimized_and_reconcile(&mut self, id: WindowId, value: bool) -> Option<()> {
        let previous = self.focused_id();
        let target = self.window_manager.get(id)?;
        let workspace = target.workspace;
        let was_focused_on_own_workspace = target.focused;
        self.window_manager.set_minimized(id, value)?;
        if !value {
            // Finding F6: restoring a window is the user attending to it, so
            // it answers an attention hint even when the restore does not
            // move focus (the taskbar's un-minimize on a background window,
            // `DbCommand::Minimize(id, false)`, and an X11 client's own
            // unminimize all land here). `focus` below clears it too when the
            // restore does take the keyboard; `clear_attention` is a no-op
            // when there was no hint.
            self.window_manager.clear_attention(id);
        }
        if value && was_focused_on_own_workspace {
            // Task 6: resolve `id`'s *own* workspace, not whichever one is
            // currently active -- `DbCommand::Minimize` can target a window
            // on an inactive workspace, and `focused_id()`/`previous` above
            // only ever reflects the active one. `refocus_after_hide` clears
            // the pointer outright when nothing qualifies, so a minimized
            // window can never linger as that workspace's `focused_window`
            // (masked only at the seat by `sync_seat_focus`'s visibility
            // filter until now).
            self.window_manager.refocus_after_hide(workspace);
        }
        // `id` itself always needs a sync (its visibility just changed),
        // even when it wasn't the focused window; `sync_focus_change` then
        // handles the successor and the seat (New-1/2/3). On restore, if the
        // model's focus pointer never left `id`, the visibility filter now
        // passes again and this same pair re-activates it and returns it the
        // keyboard.
        self.sync_window_to_scene(id);
        self.sync_focus_change(previous);
        // Drain the queued `WindowUpdated { minimized }` (and any focus-change
        // events) to D-Bus here, exactly as `set_maximized_target`/
        // `set_fullscreen_target` do. `DbCommand::Minimize` also flushes via
        // `handle_command`'s tail (a harmless second drain), but the
        // `wlr::XwaylandHandler::xwayland_request_minimize` caller does *not*
        // flow through `handle_command`, so without this an X11 app's
        // self-minimize would update the model, scene and `_NET_WM_STATE_HIDDEN`
        // yet never tell a subscribed taskbar/panel the window minimized.
        self.emit_pending();
        Some(())
    }

    /// Reconcile every model window with its client at once. Used after
    /// changes that can alter many windows' visibility in one go (workspace
    /// switch, config reload).
    ///
    /// Per-window syncing covers the focus transition's two ends on its own
    /// (every window is synced, including whichever one just lost focus), but
    /// the trailing `sync_seat_focus` is still needed for New-3's
    /// "switched to an empty workspace" case: with nothing focused *and*
    /// possibly nothing to iterate, the loop body may never run.
    pub fn sync_scene(&mut self) {
        let ids: Vec<WindowId> = self.window_manager.windows().map(|w| w.id).collect();
        for id in &ids {
            self.sync_window_to_scene(*id);
        }
        self.restack();
        self.sync_seat_focus();
    }

    /// Put the title bars back into the windows' stacking order, after more
    /// than one was synced.
    fn restack(&mut self) {
        // Review finding #1: a managed X11 window's SSD nodes are siblings of
        // its content in `Band::Toplevel` (unlike an xdg toplevel, whose
        // decoration rides its own per-window scene tree). `sync_ssd` keeps
        // them, and puts a new one right above that content, but a window that
        // is shown, raised or decorated on its own may leave the band in an
        // order that is not the model's. Restack it once all nodes exist: raise each
        // visible window bottom-to-top (reverse MRU), which lifts its content and
        // decoration nodes together, so the focused window (MRU top) ends up on
        // top with its decoration intact and no window's title bar floats over a
        // neighbour. Gated on `raise_on_focus`: with restack-on-focus disabled
        // the user has asked us not to reorder the stack, so the band is left as
        // is (fully decoupling X11 SSD from stacking order in that non-default
        // mode is the per-window-subtree follow-up).
        if self.config.behavior.raise_on_focus {
            for id in self.stacking_order_bottom_to_top() {
                self.raise(id);
            }
            self.sync_hidden_bars();
            self.restack_snap_preview();
        }
    }

    /// Raise `id` above all other windows. Nothing else does, so that the model knows
    /// the order they are painted in.
    fn raise(&mut self, id: WindowId) {
        self.wayland.raise(id);
        self.window_manager.raise(id);
    }

    /// Raise `id` as the user has asked for the window itself, by its title bar or its
    /// taskbar entry, and not only for its content: whether the focus raises is no matter.
    fn bring_forward(&mut self, id: WindowId) {
        self.raise(id);
        self.sync_hidden_bars();
        self.restack_snap_preview();
    }

    /// The visible windows from bottom to top as they are to be stacked where the
    /// focus raises — reverse focus-MRU, since [`WindowManager::windows`] yields
    /// most-recently-focused first. This is the order [`sync_scene`](Self::sync_scene)
    /// re-raises them in so each window's content and SSD nodes end up stacked in
    /// MRU order, with the focused window on top (review finding #1). Minimized
    /// and off-workspace windows are skipped — raising a hidden window would
    /// churn its X restack for no visible effect.
    fn stacking_order_bottom_to_top(&self) -> Vec<WindowId> {
        // Reuse the one visibility+ordering predicate (`visible_windows`, which
        // exists so this filter lives in exactly one place — review finding I1);
        // it yields MRU order, so reverse for bottom-to-top.
        let mut ids: Vec<WindowId> = self
            .window_manager
            .visible_windows()
            .iter()
            .map(|w| w.id)
            .collect();
        ids.reverse();
        ids
    }

    /// Ask window `id` to close.
    pub fn request_close(&mut self, id: WindowId) {
        if self.wayland.close(id) {
            // A real client: the model row stays until the client actually
            // destroys its toplevel, which lands in `forget_toplevel`.
            return;
        }
        self.wayland.forget(id);
        self.forget_window(id);
        self.emit_pending();
    }

    /// Drop every trace of `id` from the model and its side tables, then
    /// hand focus to whatever is left on the active workspace (review
    /// finding I6's coherence requirement, applied to closes as well as
    /// moves: an action right after a close must not no-op on a dangling
    /// focus pointer).
    fn forget_window(&mut self, id: WindowId) {
        self.title_icons.forget_window(id);
        self.wayland.forget(id);
        self.window_manager.remove_window(id);
        self.size_limits.remove(&id);
        self.resized.remove(&id);
        self.fullscreen_saved_geometry.remove(&id);
        self.floating.remove(&id);
        self.end_stale_grab();
        // The scene nodes went with `wayland.forget` above; this is their
        // CPU-side memo, and a window's title pixels must not outlive it
        // (ids are never reused, so a stale entry would simply leak).
        self.title_rasters.remove(&id);
        // Same reasoning: a hover/press pointed at a window that no longer
        // exists must not linger to be read by some later window's sync.
        if self.ssd_hover.is_some_and(|(hid, _)| hid == id) {
            self.ssd_hover = None;
        }
        if self.ssd_press.is_some_and(|(hid, _)| hid == id) {
            self.ssd_press = None;
        }
        if self.window_manager.focused_window().is_none() {
            let active = self.window_manager.active_workspace();
            self.window_manager.refocus_after_hide(active);
        }
        // Re-review finding New-2: picking a successor in the model was only
        // half the job -- it also has to reach the client (`Activated`) and
        // the seat (keyboard focus), and when the workspace has no successor
        // left the seat's focus has to be cleared rather than left pointing
        // at the destroyed surface. `previous` is `None` because `id` is
        // already out of the model by this point, so there is nothing left
        // to sync on the losing end.
        self.sync_focus_change(None);
    }

    /// Remove the managed X11 (Xwayland) window backing surface `id`, if any.
    ///
    /// The Xwayland counterpart of the xdg `forget_toplevel` path: drops the
    /// side-table binding and takes the model row down through the shared
    /// `forget_window` (which reseats focus and cleans up rasters/SSD/scene
    /// memos). Idempotent -- a miss on the side-table returns without touching
    /// the model -- so an unmap followed by a destroy (both fire for the same
    /// surface) and an id we were never told about are each harmless.
    fn remove_xwayland_window(&mut self, id: wlr::XwaylandSurfaceId) {
        let Some(window_id) = self.xwayland_windows.remove(&id) else {
            return;
        };
        self.forget_window(window_id);
        self.emit_pending();
    }

    /// Add a first-mapping managed (non-override-redirect) X11 surface to the
    /// `WindowManager` model and drive it out to the client through the shared
    /// path. Shared by the ordinary map and the OR→managed runtime flip.
    ///
    /// `add_window` autofocuses, so the outgoing focus is captured first, then
    /// `sync_window_to_scene` builds the SSD, positions the scene node,
    /// configures the client to the SSD content rect, activates it and reseats
    /// keyboard focus — exactly as it does for an xdg toplevel. Placement comes
    /// from [`place_managed_x11`](Self::place_managed_x11) (window-type / modal /
    /// transient-parent aware), not the plain cascade.
    fn add_managed_x11(&mut self, surface: &wlr::XwaylandSurface<'_>) {
        let sid = surface.id();
        // Before the window is synced: that sets the same state to the window's.
        let requested = surface.requested();
        let app_id = surface
            .class()
            .or_else(|| surface.instance())
            .unwrap_or_default();
        let title = surface.title().unwrap_or_default();
        let pid = surface.pid().unwrap_or(0);
        // X11 clients self-position, but a managed window is placed by the WM.
        // The client's requested size is its *content* (an X11 window has no
        // decorations), so convert it to a frame — reserving the SSD strip — via
        // the shared `frame_rect` inverse before placing, exactly as a later
        // self-configure does (review finding #2). Without this the frame was
        // set to the requested size and `sync_window_to_scene` then inset the
        // client 28px shorter than it asked, and the window jumped taller on its
        // first `ConfigureRequest`. Falls back to the placeholder content size.
        let g = surface.geometry();
        let (content_w, content_h) = if g.width > 0 && g.height > 0 {
            (g.width, g.height)
        } else {
            (PLACEHOLDER_SIZE.0, PLACEHOLDER_SIZE.1)
        };
        // Decorations are decided the same way `sync_window_to_scene` will for
        // this window (a fresh row has no client-decoration request yet, and a
        // just-mapped window is not fullscreen).
        let ssd = crate::decoration::has_ssd(&app_id, None, false);
        let content = Rectangle {
            x: 0,
            y: 0,
            width: content_w,
            height: content_h,
        };
        let frame_dims = crate::decoration::frame_rect(content, ssd);
        let geometry = self.place_managed_x11(surface, frame_dims.width, frame_dims.height);
        tracing::info!(?sid, %app_id, %title, pid, ?geometry, "managed X11 window mapped");
        let previous = self.focused_id();
        let window_id = self
            .window_manager
            .add_window(&app_id, &title, pid, geometry);
        self.xwayland_windows.insert(sid, window_id);
        self.wayland.bind_x11(window_id, sid);
        self.raise(window_id);
        self.keep_back_behind_lock(window_id, previous);
        self.sync_window_to_scene(window_id);
        self.sync_focus_change(previous);
        // What the client asked for before it was mapped, in `mapped`'s order.
        if requested.maximized {
            self.set_maximized_target(window_id, true);
        }
        if requested.fullscreen {
            self.set_fullscreen_target(window_id, true);
        }
        self.emit_pending();
    }

    /// Clamp a frame's top-left so the window — its SSD title bar included —
    /// stays reachable on an output, mirroring the map-time placement clamp
    /// (review finding #9). The output is the one the frame belongs to
    /// ([`Self::output_for_window`]), or a default without any, so a
    /// self-configuring X11 client cannot drive its only drag handle off-screen.
    /// A frame already fully on its output is returned unchanged.
    fn clamp_frame_onto_output(&self, frame: Rectangle) -> Rectangle {
        // Clamp to the *usable* area, not the full output geometry: map-time
        // placement (`center_in_area`) and the whole placement convention keep a
        // window's frame — its SSD title bar included — clear of panels'
        // exclusive zones, so a self-configuring X11 client must land in the same
        // area or its only drag handle ends up under a top panel (review finding
        // #9's own goal).
        let clamp_geo = self
            .output_for_window(frame)
            .and_then(|idx| self.outputs.get(&idx))
            .map(|o| o.usable)
            .unwrap_or(Rectangle {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            });
        let (x, y) = Self::clamp_top_left(frame.x, frame.y, frame.width, frame.height, clamp_geo);
        Rectangle { x, y, ..frame }
    }

    /// Clamp a `width`×`height` box's top-left corner so the box stays within
    /// `clamp_geo`. The `.max(clamp_geo.x/y)` guards the degenerate case of a box
    /// larger than the area, where the upper clamp bound would otherwise fall
    /// below the lower. Shared by [`clamp_frame_onto_output`](Self::clamp_frame_onto_output)
    /// and [`center_in_area`](Self::center_in_area) so the two can never disagree.
    fn clamp_top_left(x: i32, y: i32, width: i32, height: i32, clamp_geo: Rectangle) -> (i32, i32) {
        let max_x = (clamp_geo.x + clamp_geo.width - width).max(clamp_geo.x);
        let max_y = (clamp_geo.y + clamp_geo.height - height).max(clamp_geo.y);
        (x.clamp(clamp_geo.x, max_x), y.clamp(clamp_geo.y, max_y))
    }

    /// Center a `width`×`height` frame inside `area`, then clamp its top-left so
    /// it stays on the *output that `area` sits on* — not the pointer's (review
    /// finding #6). Centering a dialog over a transient parent on another monitor
    /// must keep it on the parent's monitor; the old pointer-output clamp dragged
    /// it onto whichever screen the mouse happened to rest on. `fallback` (the
    /// pointer's usable area) is used only when `area`'s output cannot be found.
    fn center_in_area(
        &self,
        area: Rectangle,
        width: i32,
        height: i32,
        fallback: Rectangle,
    ) -> (i32, i32) {
        let clamp_geo = self
            .output_for_window(area)
            .and_then(|idx| self.outputs.get(&idx))
            .map(|o| o.usable)
            .unwrap_or(fallback);
        let x = area.x + (area.width - width) / 2;
        let y = area.y + (area.height - height) / 2;
        Self::clamp_top_left(x, y, width, height, clamp_geo)
    }

    /// Choose a managed X11 window's initial frame placement from its
    /// `_NET_WM_WINDOW_TYPE`, modal hint and transient parent (M3, task 4).
    ///
    /// A dialog — or any window carrying the modal hint — is centered over its
    /// transient parent when it has one that is mapped on the active workspace,
    /// so a "Save changes?" dialog lands over the document it belongs to; with
    /// no such parent it centers on the output. A splash screen centers on the
    /// output. Everything else (normal, utility, toolbar, …) cascades, exactly
    /// as a native xdg toplevel does. The returned rectangle is the *frame*,
    /// clamped so its top-left keeps the window on the output.
    fn place_managed_x11(
        &self,
        surface: &wlr::XwaylandSurface<'_>,
        width: i32,
        height: i32,
    ) -> Rectangle {
        let output_geo = self.usable_geo_for_pointer().unwrap_or(Rectangle {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        });
        let centered_in = |area: Rectangle| self.center_in_area(area, width, height, output_geo);
        // The transient parent's frame, if it is a managed X11 window mapped on
        // the active, visible workspace — the anchor a dialog centers over.
        let parent_geo = self
            .wayland
            .runtime()
            .and_then(|rt| rt.xwayland_surface_parent(surface.id()))
            .and_then(|pid| self.xwayland_windows.get(&pid).copied())
            .and_then(|wid| self.window_manager.get(wid))
            .filter(|w| w.workspace == self.window_manager.active_workspace() && !w.minimized)
            .map(|w| w.geometry);
        let (x, y) = match surface.window_type() {
            wlr::XwaylandWindowType::Dialog => centered_in(parent_geo.unwrap_or(output_geo)),
            wlr::XwaylandWindowType::Splash => centered_in(output_geo),
            _ if surface.is_modal() => centered_in(parent_geo.unwrap_or(output_geo)),
            _ => {
                let occupied: Vec<Rectangle> = self
                    .window_manager
                    .windows_in_workspace(self.window_manager.active_workspace())
                    .iter()
                    .map(|w| w.geometry)
                    .collect();
                layout::cascade_point_in(&occupied, (width, height), 24, output_geo)
            }
        };
        Rectangle {
            x,
            y,
            width,
            height,
        }
    }

    /// Track and place a mapped override-redirect pop-up (M3). Shared by the
    /// ordinary OR map and the managed→OR runtime flip.
    ///
    /// The pop-up's scene node — built by the crate on `associate` in
    /// `Band::Toplevel` — is lifted into `Band::Top` (above every managed
    /// toplevel, below the lock/overlay bands), positioned at the client's own
    /// coordinates, and raised so a newer pop-up sits over an older one. No SSD
    /// is ever attached. A focus-taking pop-up (a keyboard-navigable menu) is
    /// then handed the seat keyboard.
    fn map_override_redirect(&mut self, surface: &wlr::XwaylandSurface<'_>) {
        let sid = surface.id();
        let g = surface.geometry();
        let geometry = Rectangle {
            x: g.x,
            y: g.y,
            width: g.width.max(1),
            height: g.height.max(1),
        };
        let wants_focus = surface.override_redirect_wants_focus();
        tracing::info!(
            ?sid,
            ?geometry,
            wants_focus,
            "override-redirect X11 surface mapped"
        );
        if let Some(rt) = self.wayland.runtime() {
            rt.reparent_xwayland_surface_to_band(sid, wlr::Band::Top);
            rt.set_xwayland_surface_position(sid, geometry.x, geometry.y);
            rt.raise_xwayland_surface(sid);
        }
        self.override_redirect
            .insert(sid, OverrideRedirectSurface { geometry });
        if wants_focus {
            self.focus_override_redirect(sid);
        }
    }

    /// Hand the seat keyboard to a focus-taking OR pop-up and remember it holds
    /// it, so `sync_seat_focus` leaves it alone until it goes away.
    fn focus_override_redirect(&mut self, sid: wlr::XwaylandSurfaceId) {
        // Activation and the keyboard push go through the focus helper
        // together: either can move the seat off a composing text input.
        let focused = self.change_keyboard_focus(|rt| {
            rt.activate_xwayland_surface(sid, true);
            rt.focus_xwayland_surface_keyboard(sid)
        });
        // It is in the way only for now; see `sync_seat_focus`.
        let later = focused == Some(None) && self.runtime_has_explicit_grab();
        self.seat_sync_owed |= later;
        if later || focused.is_some_and(|focused| focused.is_some()) {
            // Push onto the keyboard stack as the new top holder; move it up if
            // it was already present (a re-focus), so the stack never grows a
            // duplicate and `last()` always names the true current holder.
            self.or_keyboard_stack.retain(|&id| id != sid);
            self.or_keyboard_stack.push(sid);
            self.layer_over_menus = false;
            self.window_over_menus = None;
        }
    }

    /// The OR pop-up that is to have the keyboard: the last that took it, unless
    /// a layer surface did after it.
    fn menu_with_keyboard(&self) -> Option<wlr::XwaylandSurfaceId> {
        let layer_has_it =
            self.layer_over_menus && layer_holds_keyboard_focus(self.layer_focus, &self.layers);
        let over = layer_has_it || self.promoted_window_has_keyboard();
        let menu = self.or_keyboard_stack.last().filter(|_| !over);
        menu.copied()
            .filter(|sid| self.override_redirect.contains_key(sid))
    }

    /// Whether the window that an X11 menu turned into has the keyboard, over
    /// the menus and layer surfaces that it had it over.
    fn promoted_window_has_keyboard(&self) -> bool {
        self.window_over_menus.is_some_and(|id| {
            self.window_manager.get(id).is_some() && self.focused_id() == Some(id)
        })
    }

    /// Drop a mapped OR pop-up from the side-table, if present, and reconcile the
    /// keyboard stack (review finding #7). Idempotent against an id that was never
    /// an OR surface (a managed window, or one we were never told about), so the
    /// unmap/destroy paths can call it blindly.
    ///
    /// If the closing pop-up was the current keyboard holder (the top of the
    /// stack), the keyboard returns to the parent menu still beneath it; only
    /// when the stack empties does `sync_seat_focus` fall through to the model's
    /// focused window. A pop-up closing from the *middle* of the stack (a parent
    /// dismissed while its submenu is still open) is simply spliced out, leaving
    /// the current holder untouched.
    fn remove_override_redirect(&mut self, sid: wlr::XwaylandSurfaceId) {
        if self.override_redirect.remove(&sid).is_none() {
            return;
        }
        let was_holder = self.or_keyboard_stack.last() == Some(&sid);
        self.or_keyboard_stack.retain(|&id| id != sid);
        if was_holder {
            if let Some(parent) = self.menu_with_keyboard() {
                // Hand the keyboard back to the still-open parent menu.
                self.focus_override_redirect(parent);
            } else {
                // Stack empty: the guard in `sync_seat_focus` now falls through
                // to the model's focused window (or clears the seat if none).
                self.sync_seat_focus();
            }
        }
    }

    /// Toggle fullscreen state for a window. When entering fullscreen, saves the
    /// current geometry and sets geometry to the output rect. When exiting, restores
    /// the saved geometry. Emits WindowUpdated event.
    pub fn toggle_fullscreen(&mut self, id: WindowId) -> Option<()> {
        let w = self.window_manager.get(id)?;
        let target = !w.fullscreen;
        self.set_fullscreen_target(id, target)
    }

    /// Set fullscreen to an explicit `target` value, saving/restoring
    /// geometry exactly like `toggle_fullscreen` (which is now a thin
    /// `target = !current` wrapper around this). Added for task 12's
    /// `DbCommand::Fullscreen(id, toggle)` D-Bus command, whose `toggle`
    /// argument (despite the name -- it's the interface method's parameter
    /// name from the brief) is an explicit target state, not a flip
    /// request; a `FullscreenWindow(id, true)` call on an
    /// already-fullscreen window must stay a no-op rather than treating the
    /// current geometry as a fresh "pre-fullscreen" save point and
    /// clobbering the real one.
    pub fn set_fullscreen_target(&mut self, id: WindowId, target: bool) -> Option<()> {
        let w = self.window_manager.get(id)?;
        if w.fullscreen == target {
            return Some(());
        }
        self.let_go_of(id);
        let w = self.window_manager.get(id)?;
        // H1: resolved via the window's own frame center
        // (`output_for_window`), not the pointer -- this is reached from
        // client requests and `DbCommand::Fullscreen`, neither of which
        // correlates the pointer with the target window, so the old
        // `output_for_pointer` call fullscreened onto whatever output the
        // mouse happened to be resting on. `w.geometry` is read here,
        // before the borrow on `w` would otherwise need to outlive the
        // mutable calls below.
        let geometry = w.geometry;
        let output_geo = self
            .output_for_window(geometry)
            .and_then(|idx| self.outputs.get(&idx))
            .map(|o| o.geometry)?;
        self.window_manager.set_fullscreen(id, target)?;
        if target {
            // Save current geometry before entering fullscreen
            if let Some(w) = self.window_manager.get(id) {
                self.fullscreen_saved_geometry.insert(id, w.geometry);
            }
            self.window_manager.set_geometry(id, output_geo)?;
        } else {
            // Restore saved geometry when exiting fullscreen
            let saved = self.fullscreen_saved_geometry.remove(&id)?;
            self.window_manager.set_geometry(id, saved)?;
        }
        self.sync_window_to_scene(id);
        self.emit_pending();
        Some(())
    }

    /// Toggle maximized state for `id`.
    pub fn toggle_maximized(&mut self, id: WindowId) -> Option<()> {
        let target = !self.window_manager.get(id)?.maximized;
        self.set_maximized_target(id, target)
    }

    /// Set maximized to an explicit `target`: the output rect inset by
    /// `snap_gap`, or where the window last floated.
    ///
    /// Review finding I5: `toggle_maximized` used to flip a flag and emit,
    /// with no geometry and no configure -- the maximize button, the
    /// `MaximizeWindow` D-Bus method, and the client's own
    /// `xdg_toplevel.set_maximized` were all visual no-ops.
    pub fn set_maximized_target(&mut self, id: WindowId, target: bool) -> Option<()> {
        if self.window_manager.get(id)?.maximized == target {
            return Some(());
        }
        // It may be maximized again by this.
        self.let_go_of(id);
        let w = self.window_manager.get(id)?;
        if w.maximized == target {
            return Some(());
        }
        // Maximize honors the usable area (panels' exclusive zones carve
        // into it); fullscreen, just above, deliberately keeps the full
        // `geometry` instead.
        //
        // H1: resolved via the window's own frame center
        // (`output_for_window`), not the pointer -- see
        // `set_fullscreen_target`'s identical fix just above for why.
        let geometry = w.geometry;
        let output_geo = self
            .output_for_window(geometry)
            .and_then(|idx| self.outputs.get(&idx))
            .map(|o| o.usable)?;
        if target {
            self.unfloat(id, None);
            self.window_manager.set_maximized(id, true)?;
            let gap = self.config.appearance.snap_gap;
            self.place(id, layout::maximized_geometry(output_geo, gap));
        } else {
            self.float(id);
        }
        self.sync_window_to_scene(id);
        self.emit_pending();
        Some(())
    }

    /// Where window `id` is, or will be once it is no longer fullscreen.
    fn placement(&self, id: WindowId) -> Option<Rectangle> {
        let w = self.window_manager.get(id)?;
        let below = self.fullscreen_saved_geometry.get(&id);
        Some(below.copied().unwrap_or(w.geometry))
    }

    /// Have [`Self::placement`] be `geometry`.
    fn place(&mut self, id: WindowId, geometry: Rectangle) {
        match self.fullscreen_saved_geometry.get_mut(&id) {
            Some(below) => *below = geometry,
            None => {
                self.window_manager.set_geometry(id, geometry);
            }
        }
    }

    /// Remember where window `id` floats, if it does, as it is about not to.
    fn unfloat(&mut self, id: WindowId, snapped: Option<SnapZone>) {
        if let Some(geometry) = self.placement(id) {
            let floating = Floating { geometry, snapped };
            self.floating.entry(id).or_insert(floating).snapped = snapped;
        }
    }

    /// Have window `id` neither maximized nor snapped, where it last floated.
    fn float(&mut self, id: WindowId) {
        if self.window_manager.get(id).is_some_and(|w| w.maximized) {
            self.window_manager.set_maximized(id, false);
        }
        if let Some(floating) = self.floating.remove(&id) {
            self.place(id, floating.geometry);
        }
    }

    /// Apply a client-requested maximize/unmaximize for `toplevel`, reporting
    /// whether the model actually changed -- i.e. whether
    /// `sync_window_to_scene` will have sent the client a configure of its
    /// own. `false` (unknown toplevel, state already as requested, or a
    /// failed precondition such as no known output) tells the caller to
    /// answer with a bare configure instead, so the request is never left
    /// unanswered.
    ///
    /// Refused behind the lock, where nobody sees who covers the desktop. The
    /// way back is not.
    ///
    /// Wired to `ToplevelHandler::request_maximize`.
    pub fn reconcile_maximized(
        &mut self,
        toplevel: crate::wayland::ToplevelKey,
        target: bool,
    ) -> bool {
        let Some(id) = self.wayland.window_for(toplevel) else {
            return false;
        };
        let changes = self
            .window_manager
            .get(id)
            .is_some_and(|w| w.maximized != target);
        let changes = changes && !(target && self.session_locked);
        changes && self.set_maximized_target(id, target).is_some()
    }

    /// Fullscreen counterpart of [`Self::reconcile_maximized`]; same
    /// "did a configure actually go out" contract. Wired to
    /// `ToplevelHandler::request_fullscreen`.
    pub fn reconcile_fullscreen(
        &mut self,
        toplevel: crate::wayland::ToplevelKey,
        target: bool,
    ) -> bool {
        let Some(id) = self.wayland.window_for(toplevel) else {
            return false;
        };
        let changes = self
            .window_manager
            .get(id)
            .is_some_and(|w| w.fullscreen != target);
        let changes = changes && !(target && self.session_locked);
        changes && self.set_fullscreen_target(id, target).is_some()
    }

    /// Synchronously reload the config from `self.registry` and apply it.
    /// Returns the events `apply_config` produced (which already includes a
    /// trailing `Event::ConfigReloaded` -- see that method's doc -- so
    /// nothing is pushed again here).
    ///
    /// This is the *synchronous* load+apply path -- both the load and the
    /// apply happen on whatever thread calls it, in one blocking call. It
    /// exists for tests (task-13's Step-1 test calls it against a temp DB,
    /// where the extra thread hop of the async path would just be noise)
    /// and is *not* wired to either live reload trigger: per the module's
    /// threading requirement, the redb I/O + JSON parse must never run on
    /// the render loop, so neither `handle_command`'s `ReloadConfig` arm nor
    /// `apply_action`'s `"reload"` arm calls this directly -- they both go
    /// through `spawn_config_reload`'s worker-thread + channel path instead,
    /// which lands on `apply_reloaded_config` (the same apply+emit tail this
    /// method also uses) once the load finishes off-loop.
    ///
    /// NOTE (brief deviation): the brief's Step-3 sample pushed a *second*
    /// `Event::ConfigReloaded(self.config.appearance.clone())` after calling
    /// `apply_config`. `apply_config` (task 11) already appends its own
    /// `Event::ConfigReloaded(cfg.appearance.clone())` to the vec it
    /// returns, so following the sample literally would emit the signal
    /// twice per reload -- a genuine duplicate-event bug, not just
    /// transcription noise (the standing human ruling is to fix genuine
    /// sample bugs and document them here). Dropped; `apply_config`'s event
    /// is the one and only `ConfigReloaded` this path emits.
    pub fn reload_config_from_disk(&mut self) -> Vec<Event> {
        let Some(registry) = self.registry.clone() else {
            return Vec::new();
        };
        self.forget_saved_displays();
        match Config::load(&registry) {
            Ok(cfg) => self.apply_reloaded_config(cfg),
            Err(err) => {
                tracing::warn!(%err, "config reload failed; keeping current config");
                Vec::new()
            }
        }
    }

    /// Apply a `Config` (already loaded, whether synchronously by
    /// `reload_config_from_disk` or on a worker thread by
    /// `handle_command`'s `ReloadConfig` async path): calls `apply_config`,
    /// pushes its events onto the ordinary seq-tagged event queue, and flushes them
    /// immediately (via `emit_pending`) so the D-Bus emitter thread
    /// observes `ConfigReloaded` (and any `WindowClosed`/`WorkspaceList`/
    /// terminal `AltTabState` it carries) right away rather than waiting for
    /// some unrelated later mutation to flush the queue. Returns the same
    /// events, for callers (like `reload_config_from_disk`'s test) that want
    /// to inspect what was produced.
    ///
    /// The first config that could be read brings the saved displays. They apply to
    /// the outputs that are on, but for those that were changed before. Of a later one only the
    /// places do, if they are others than what is known. One that was changed here and not saved
    /// when it was read stays as it is.
    pub fn apply_reloaded_config(&mut self, mut cfg: Config) -> Vec<Event> {
        let changed = match std::mem::replace(&mut self.displays_loaded, true) {
            true => None,
            false => Some(std::mem::take(&mut self.config.displays)),
        };
        let asked_unread = std::mem::take(&mut self.asked_unread);
        if let Some(changed) = &changed {
            self.arrangement.reload(&cfg.displays);
            for asked in &asked_unread {
                self.arrangement.ask(asked);
            }
            Self::keep_changed_displays(&mut cfg.displays, changed);
        } else {
            let mut ours = self.config.displays.clone();
            ours.retain(|display| self.changed_displays.contains_key(&display.name));
            Self::keep_changed_displays(&mut cfg.displays, &ours);
        }
        // Whoever saved one without a place has nothing against where it is.
        let mut replaced = Vec::new();
        if changed.is_none() {
            for saved in cfg
                .displays
                .iter_mut()
                .filter(|saved| saved.place.is_none())
            {
                let mut known = self.config.displays.iter();
                let known = known.find(|known| known.name == saved.name);
                saved.place = known.and_then(|known| known.place);
                if saved.place.is_some() {
                    replaced.push(saved.name.clone());
                }
            }
        }
        // Any other place than what is known is not from here.
        let is_as_known = |saved: &icedtea_registry_schema::DisplayConfig| {
            let mut known = self.config.displays.iter();
            saved.place.is_none()
                || known.any(|known| (&known.name, known.place) == (&saved.name, saved.place))
        };
        let is_moved = changed.is_none() && !cfg.displays.iter().all(is_as_known);
        if is_moved {
            self.arrangement.reload(&cfg.displays);
        }
        // Captured before `apply_config` overwrites `self.config` -- this is
        // the only way to tell whether the wallpaper *path* changed rather
        // than merely being reapplied. Resolved through the same fallback the
        // boot path uses, so a clear (Some -> None) is compared and spawned as
        // the installed default, not as `None` (which would go flat).
        let old_wallpaper = self.resolved_wallpaper();
        let old_gap = self.config.appearance.snap_gap;

        let events = self.apply_config(cfg);
        // Review finding I2: these used to be extended onto a separate
        // `pending_config_events` vec that bypassed the sequence counter
        // entirely, so the reload's events went out with no seq of their
        // own. `apply_config`'s returned `events` (the summary
        // `WorkspaceList`/`ConfigReloaded`, plus a terminal `AltTabState` if
        // a cycle was in flight) are the ones without a seq yet; pushing them
        // through the ordinary queue gives each a real, monotonically
        // increasing seq after any per-window events `apply_config` already
        // queued (e.g. a workspace migration's `WindowUpdated`), preserving
        // their order.
        for ev in &events {
            self.window_manager.push_event(ev.clone());
        }

        // Task 14 gap-close: `apply_config` swaps `self.config` in but never
        // touched anything downstream of it -- the background rect kept the
        // old color, a wallpaper path change never re-decoded, and
        // (already covered above via `apply_config`'s own
        // `input::warn_about_keybindings` call) keybinding revalidation was
        // the one piece that already worked.
        if let Some(bg) = self.background
            && let Some(runtime) = self.wayland.runtime()
        {
            runtime.set_rect_color(bg, render::wallpaper_color(&self.config.appearance));
        }
        self.sync_snap_preview();
        if self.config.appearance.snap_gap != old_gap {
            self.arrange_layers();
        }
        let new_wallpaper = self.resolved_wallpaper();
        if new_wallpaper != old_wallpaper {
            // Carried-forward obligation (task 7 review): clear the decoded
            // image and tear down every wallpaper node *before* the fresh
            // decode can land, so `sync_wallpaper_nodes`'s existing-node
            // branch (which never refreshes pixels in place -- see its own
            // doc) is never asked to show stale pixels under a new path.
            self.wallpaper.set_decoded(None);
            self.sync_wallpaper_nodes();
            self.spawn_wallpaper(new_wallpaper);
        }
        // `apply_config` now preserves every window row across the reload, so
        // this re-sync repaints the surviving windows against the swapped-in
        // appearance (palette/bar colors) -- exactly the case this
        // unconditional call was left in place to cover.
        self.sync_scene();

        self.emit_pending();
        if is_moved && let Some(runtime) = self.wayland.runtime().cloned() {
            self.settle_outputs(&runtime);
        }
        self.spawn_config_save(&replaced);
        if let Some(changed) = changed {
            self.apply_saved_displays(&changed);
            let mut names: Vec<String> = changed.into_iter().map(|display| display.name).collect();
            let is_asked = !names.is_empty() || !asked_unread.is_empty();
            if let Some(runtime) = self.wayland.runtime().cloned().filter(|_| is_asked) {
                // They may have got another mode just now.
                let asked = self.asked(&runtime, &[]);
                self.arrangement.ask(&asked);
                names.extend(self.save_the_others(&runtime, &[]));
                names.extend(self.save_places(&asked));
            }
            self.spawn_config_save(&names);
        }
        events
    }

    /// Put what was `changed` before `saved` was known over it.
    fn keep_changed_displays(
        saved: &mut Vec<icedtea_registry_schema::DisplayConfig>,
        changed: &[icedtea_registry_schema::DisplayConfig],
    ) {
        for change in changed {
            match saved.iter_mut().find(|saved| saved.name == change.name) {
                // It was disabled, and nothing else was said of it.
                Some(saved) if !change.enabled && change.width <= 0 => saved.enabled = false,
                Some(saved) => *saved = change.clone(),
                None => saved.push(change.clone()),
            }
        }
    }

    /// Have the outputs be as they were saved, but for those that were `changed`.
    /// One that is off stays off.
    fn apply_saved_displays(&mut self, changed: &[icedtea_registry_schema::DisplayConfig]) {
        let Some(runtime) = self.wayland.runtime().cloned() else {
            return;
        };
        let displays = self.config.displays.iter();
        let saved: HashMap<String, bool> = displays
            .filter(|saved| !changed.iter().any(|change| change.name == saved.name))
            .map(|saved| (saved.name.clone(), saved.enabled))
            .collect();
        for off in self.off_outputs.values_mut() {
            if saved.get(&off.name) == Some(&false) {
                off.why = OffReason::Disabled;
            }
        }
        let mut lit: Vec<(String, wlr::OutputId, u32, bool)> = self
            .output_ids
            .iter()
            .filter_map(|(id, index)| {
                let name = &self.outputs.get(index)?.name;
                Some((name.clone(), *id, *index, *saved.get(name)?))
            })
            .collect();
        // The first one stands in if all are disabled, as in `settle_stand_in`.
        lit.sort_by(|a, b| b.0.cmp(&a.0));
        for (name, id, index, is_enabled) in lit {
            if !is_enabled && self.outputs.len() > 1 {
                match self.disable_output(&runtime, id) {
                    Some(Ok(())) => self.output_went_off(id, name, OffReason::Disabled),
                    Some(Err(err)) => {
                        tracing::error!(%err, %name, "cannot switch off the disabled output");
                        self.stand_in.push(id);
                        self.relight_later(std::time::Instant::now(), None);
                    }
                    None => {}
                }
                continue;
            }
            if !is_enabled {
                self.stand_in.push(id);
            }
            // If that fails it is on still, as it was.
            let _ = self.relight_output(&runtime, index, &name);
        }
        self.settle_outputs(&runtime);
    }

    /// Spawn the off-loop worker thread shared by both async reload
    /// triggers -- `handle_command`'s `DbCommand::ReloadConfig` arm and
    /// `apply_action`'s `"reload"` arm (bound to `SUPER+SHIFT+r` by
    /// default). Loads `self.config_path` (falling back to
    /// `icedtea_registry_schema::default_db_path()`) on the worker thread and ships
    /// the result back over `config_reload_tx`; `drain_config_reload` picks
    /// it up on the next turn once it arrives. A no-op if `config_reload_tx`
    /// hasn't been wired yet (only possible before `set_config_reload_sender`
    /// has run).
    fn spawn_config_reload(&mut self) {
        if let Some(asked_again) = &mut self.loading {
            *asked_again = true;
            return;
        }
        let Some(tx) = self.config_reload_tx.clone() else {
            return;
        };
        let Some(registry) = self.registry.clone() else {
            return;
        };
        // `try_clone` dup(2)s the wake pipe's write half so the worker
        // thread owns a handle it can move across the `'static` bound
        // rather than borrowing `self`'s. `None` (no test wires this, and a
        // failed `try_clone` degrades the same way) means no wake is sent
        // and `drain_config_reload`'s periodic poll from `should_stop`
        // remains the only way the result is ever picked up -- exactly the
        // pre-wake-pipe behavior, not a regression.
        let wake = self
            .config_reload_wake
            .as_ref()
            .and_then(|w| w.try_clone().ok());
        let is_first = !self.displays_loaded;
        self.forget_saved_displays();
        self.loading = Some(false);
        std::thread::spawn(move || {
            // After a failed load (the registry is unreachable) the render loop
            // keeps its current `self.config`. The first one is tried until it
            // succeeds: no display is saved without it.
            let load = || Config::load(&registry);
            let loaded = if is_first {
                Some(icedtea_registry_schema::loading::until_it_works(load))
            } else {
                load()
                    .inspect_err(|err| {
                        tracing::warn!(%err, "config reload failed; keeping current config");
                    })
                    .ok()
            };
            let _ = tx.send(loaded);
            if let Some(wake) = wake {
                crate::backend::wake(&wake);
            }
        });
    }

    /// Before the settings are read: what is stored by now of the displays is in there.
    fn forget_saved_displays(&mut self) {
        let stored = self.display_saves.1.lock();
        let stored = stored.unwrap_or_else(PoisonError::into_inner);
        self.changed_displays
            .retain(|name, save| stored.get(name).is_none_or(|stored| stored < save));
    }

    /// Persist what `config.displays` has for the outputs `names`, off the render loop:
    /// `output_configuration_applied` runs underneath a wlroots `extern "C"` frame, so
    /// it must never wait for the registry.
    ///
    /// Only those: what is known here of the others may be older than what is stored.
    /// One worker writes them all, in the order they come in ([`save_displays`]).
    ///
    /// Before the saved displays are known this does nothing: the changes are saved
    /// once they are, see [`Self::apply_reloaded_config`].
    fn spawn_config_save(&mut self, names: &[impl AsRef<str>]) {
        if !self.displays_loaded {
            return;
        }
        let Some(registry) = self.registry.clone() else {
            return;
        };
        let displays = self.config.displays.iter();
        let changed: Vec<_> = displays
            .filter(|display| names.iter().any(|name| name.as_ref() == display.name))
            .cloned()
            .collect();
        if changed.is_empty() {
            return;
        }
        self.display_saves.0 += 1;
        for display in &changed {
            let save = self.display_saves.0;
            self.changed_displays.insert(display.name.clone(), save);
        }
        let stored = &self.display_saves.1;
        let saver = self.display_saver.get_or_insert_with(|| {
            let (saver, changes) = crossbeam_channel::unbounded();
            let save = move |displays: &[_]| {
                icedtea_registry_schema::DisplayConfig::save_all(&registry, displays)
            };
            let stored = std::sync::Arc::clone(stored);
            std::thread::spawn(move || save_displays(&changes, save, SAVE_AGAIN, &stored));
            saver
        });
        let _ = saver.send(changed);
    }

    /// Switch an output on, wherever that is asked for: a hotplug, a power
    /// request, or a locker that has to cover it. Returns the scale it has then.
    ///
    /// First of all it is lit, in its preferred mode, or else in any other that it
    /// takes: nothing that was saved is worth a dark screen. wlroots wants it
    /// enabled before a custom mode is set, too. Then comes what was saved for it,
    /// each part on its own: a mode that a new panel does not have is no reason to
    /// drop a scale that is still good. One without a size has no saved mode.
    ///
    /// # Errors
    ///
    /// When no mode lights it.
    pub(crate) fn light_output(&self, output: &wlr::Output<'_>, name: &str) -> wlr::Result<f64> {
        let cannot_light = &self.cannot_light_for_test;
        if cannot_light.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(wlr::Error::Operation("not lit, for a test"));
        }
        if let Err(err) = output.enable_with_preferred_mode() {
            tracing::error!(%err, %name, "the preferred mode does not light the output; trying the others");
            let lit = output.modes().iter().any(|mode| {
                let mut state = output.state();
                state.set_enabled(true);
                state.set_custom_mode(mode.width, mode.height, mode.refresh_mhz);
                state.commit().is_ok()
            });
            if !lit {
                return Err(err);
            }
        }
        let saved = self.config.displays.iter().find(|d| d.name == name);
        let Some(saved) = saved else {
            return Ok(1.0);
        };
        if saved.width > 0
            && saved.height > 0
            && let Err(err) = output.set_mode(saved.width, saved.height, saved.refresh_mhz)
        {
            tracing::warn!(%err, %name, "the saved mode was refused");
        }
        let mut scale = Self::guarded_scale(saved.scale);
        if let Err(err) = output.set_scale(scale) {
            tracing::warn!(%err, %name, "the saved scale was refused");
            scale = 1.0;
        }
        if let Err(err) = output.set_transform(Self::transform_from_i32(saved.transform)) {
            tracing::warn!(%err, %name, "the saved transform was refused");
        }
        Ok(f64::from(scale))
    }

    /// Put the outputs where they are in the [arrangement](Arrangement), and know what they are
    /// like now. Returns whether anything has changed.
    fn place_outputs(&mut self, runtime: &wlr::Runtime) -> bool {
        let mut ids: Vec<(u32, wlr::OutputId)> = self
            .output_ids
            .iter()
            .map(|(id, index)| (*index, *id))
            .collect();
        ids.sort_by_key(|(index, _)| *index);
        ids.retain(|(index, _)| self.outputs.contains_key(index));
        let on: Vec<(&str, (i32, i32))> = ids
            .iter()
            .filter_map(|(index, id)| {
                let output = self.outputs.get(index)?;
                let known = (output.geometry.width, output.geometry.height);
                let size = runtime.output_layout_box(*id);
                let size = size.map_or(known, |(_, _, width, height)| (width, height));
                Some((&*output.name, size))
            })
            .collect();
        let sizes: Vec<_> = on.iter().map(|(_, size)| *size).collect();
        let places = self.arrangement.places(&on);
        let at = self
            .pointer_at
            .unwrap_or_else(|| runtime.pointer_position());
        let under = ids.iter().filter_map(|(index, _)| {
            let output = self.outputs.get(index)?;
            let was = output.told;
            let (dx, dy) = (at.0 - f64::from(was.x), at.1 - f64::from(was.y));
            let is_on = (0.0..f64::from(was.width)).contains(&dx)
                && (0.0..f64::from(was.height)).contains(&dy);
            // One that has only come now has yet to get its place.
            is_on.then_some((output.settled.is_none(), *index, was, (dx, dy)))
        });
        let under = under.min_by_key(|(is_new, index, ..)| (*is_new, *index));
        let mut has_changed = false;
        for ((index, id), ((x, y), (width, height))) in
            ids.iter().zip(places.into_iter().zip(sizes))
        {
            let is = runtime.output_layout_box(*id);
            if is.is_none_or(|(is_x, is_y, ..)| (is_x, is_y) != (x, y)) {
                has_changed = true;
                if runtime.set_output_position(*id, x, y).is_none() {
                    tracing::warn!(x, y, "the output cannot be placed");
                }
            }
            if let Some(output) = self.outputs.get_mut(index) {
                let geometry = icedtea_contract::Rectangle {
                    x,
                    y,
                    width,
                    height,
                };
                has_changed |= output.geometry != geometry;
                output.geometry = geometry;
                output.told = geometry;
            }
        }
        // The pointer stays where it is on its output, or as near as that still goes.
        if let Some((_, index, was, (dx, dy))) = under
            && let Some(is) = self.outputs.get(&index).map(|output| output.told)
            && (has_changed || is != was)
        {
            let to = |at: i32, long: i32, by: f64| {
                let is_on = by < f64::from(long);
                f64::from(at) + if is_on { by } else { f64::from(long - 1) }
            };
            runtime.warp_cursor(to(is.x, is.width, dx), to(is.y, is.height, dy));
        }
        let is_at = runtime.pointer_position();
        if self.pointer_at.is_some_and(|at| at != is_at) {
            self.pointer_at = Some(is_at);
            self.pointer_location = (is_at.0 as i32, is_at.1 as i32);
            self.note_cursor_at(self.pointer_location);
        }
        has_changed
    }

    /// Tell the clients of the output manager what the outputs are like. One that is off is
    /// where it would be if it were switched on: so a client that repeats that means it.
    fn tell_outputs(&mut self, runtime: &wlr::Runtime) {
        let on = self.outputs.values();
        let on = on.map(|output| {
            (
                &*output.name,
                (output.geometry.width, output.geometry.height),
            )
        });
        let mut all: Vec<(&str, (i32, i32))> = on.collect();
        for (id, off) in &mut self.off_outputs {
            off.told = (0, 0);
            let is = runtime.output_layout_box(*id);
            let size = is.map(|(_, _, width, height)| (width, height));
            let mut saved = self.config.displays.iter();
            let saved = saved.find(|saved| saved.name == off.name);
            let known = saved.map(crate::arrangement::saved_size);
            let known = known.or_else(|| self.arrangement.size(&off.name));
            if let Some(size) = size.or(known) {
                all.push((&off.name, size));
                let mut places = self.arrangement.places(&all);
                let (to_x, to_y) = places.pop().unwrap_or_default();
                all.pop();
                // The others may go along then. Next to where they are now, so that a client
                // that says as much of all does not mean another place.
                let is = self.outputs.values().map(OutputSurface::told_at);
                let first = is.zip(places).min();
                let by = first.map_or((0, 0), |(is, would)| (is.0 - would.0, is.1 - would.1));
                off.told = (to_x + by.0, to_y + by.1);
            }
            let (x, y) = off.told;
            // Nothing is there, and the pointer is not to get there. One that is powered off
            // stays: a client can only have it powered on while it is told of it.
            if off.why == OffReason::Disabled {
                let _ = runtime.remove_from_layout(*id, x, y);
            } else if is.is_some_and(|(is_x, is_y, ..)| (is_x, is_y) != (x, y)) {
                let _ = runtime.set_output_position(*id, x, y);
            }
        }
        runtime.update_output_manager_state();
    }

    /// The outputs that are on with `heads`, and where those have them.
    fn asked(&self, runtime: &wlr::Runtime, heads: &[wlr::AppliedHead]) -> Vec<Asked> {
        let on = self.output_ids.iter().filter_map(|(id, index)| {
            let output = self.outputs.get(index)?;
            Some((*id, &output.name, output.told_at(), true))
        });
        let off = self.off_outputs.iter();
        let off = off.map(|(id, off)| (*id, &off.name, off.told, false));
        let is_any_moved = self.outputs.values().any(|output| {
            let mut heads = heads.iter().filter(|head| head.enabled);
            let head = heads.find(|head| head.name.as_ref() == Some(&output.name));
            head.is_some_and(|head| (head.x, head.y) != output.told_at())
        });
        let known: Vec<_> = on.chain(off).collect();
        let size_of = |id: wlr::OutputId| {
            let size = runtime.output_layout_box(id);
            size.map(|(_, _, width, height)| (width, height))
        };
        let all = heads;
        let asked = known.iter().filter_map(|&(id, name, told, is_on)| {
            let mut heads = heads.iter();
            let head = heads.find(|head| head.name.as_ref() == Some(name));
            if !head.map_or(is_on, |head| head.enabled) {
                return None;
            }
            let size = size_of(id).or(head.map(|head| (head.width, head.height)))?;
            // No client is told where one is that is off, and some then say 0,0. They do not
            // mean it if another one is there.
            let is_blind = |(x, y): (i32, i32)| {
                let is_in_the_way = |other: &wlr::AppliedHead| {
                    let mut known = known.iter();
                    let of = known.find(|(_, name, ..)| other.name.as_ref() == Some(*name));
                    let long = of.and_then(|(id, ..)| size_of(*id));
                    let long = long.unwrap_or((other.width, other.height));
                    other.enabled
                        && other.name.as_ref() != Some(name)
                        && other.x < size.0
                        && other.y < size.1
                        && other.x + long.0 > 0
                        && other.y + long.1 > 0
                };
                !is_on && !is_any_moved && (x, y) == (0, 0) && all.iter().any(is_in_the_way)
            };
            Some(Asked {
                name: name.clone(),
                size,
                told,
                place: head
                    .map(|head| (head.x, head.y))
                    .filter(|place| !is_blind(*place)),
            })
        });
        let mut asked: Vec<Asked> = asked.collect();
        asked.sort_by(|a, b| a.name.cmp(&b.name));
        asked
    }

    /// Have the saved displays be where the outputs are to each other with those `on` like that.
    /// Returns those that this has changed.
    fn save_places(&mut self, on: &[Asked]) -> Vec<String> {
        let arrangement = self.arrangement.sized(on);
        let mut changed = Vec::new();
        for display in &mut self.config.displays {
            if let Some((x, y)) = arrangement.place(&display.name)
                && Some((x, y)) != display.place
            {
                display.place = Some((x, y));
                changed.push(display.name.clone());
            }
        }
        changed
    }

    /// Have all outputs that are here be saved, now that one is: how they are to each other can
    /// only be saved of all. Returns those that were not.
    fn save_the_others(
        &mut self,
        runtime: &wlr::Runtime,
        heads: &[wlr::AppliedHead],
    ) -> Vec<String> {
        let is_saved =
            |state: &Self, name: &str| state.config.displays.iter().any(|saved| saved.name == name);
        let on = self.outputs.values();
        let on = on.map(|output| (&output.name, output.scale, true));
        let off = self.off_outputs.values();
        let off = off.map(|off| (&off.name, 1.0, off.why != OffReason::Disabled));
        let mut others: Vec<_> = on
            .chain(off)
            .filter(|(name, ..)| !name.is_empty() && !is_saved(self, name))
            .map(|(name, scale, enabled)| (name.clone(), scale, enabled))
            .collect();
        others.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, scale, enabled) in &others {
            let is_it = |head: &&wlr::AppliedHead| head.name.as_ref() == Some(name);
            if let Some(head) = heads.iter().filter(|head| head.enabled).find(is_it) {
                self.upsert_displays_from_heads(std::slice::from_ref(head));
                continue;
            }
            // In its preferred mode, see below.
            self.config
                .displays
                .push(icedtea_registry_schema::DisplayConfig {
                    name: name.clone(),
                    enabled: *enabled,
                    width: 0,
                    height: 0,
                    refresh_mhz: 0,
                    place: None,
                    scale: *scale,
                    transform: 0,
                });
        }
        // One without a mode has its preferred one. But how large it is counts for where the
        // others are.
        let on = self.output_ids.iter().filter_map(|(id, index)| {
            let output = self.outputs.get(index)?;
            Some((*id, &output.name))
        });
        let off = self.off_outputs.iter().map(|(id, off)| (*id, &off.name));
        let mut changed: Vec<String> = others.into_iter().map(|(name, ..)| name).collect();
        for (id, name) in on.chain(off) {
            let mut displays = self.config.displays.iter_mut();
            let saved = displays.find(|saved| saved.name == *name && saved.width <= 0);
            let (Some(saved), Some(output)) = (saved, runtime.output(id)) else {
                continue;
            };
            let modes = output.modes();
            let mode = modes.iter().find(|mode| mode.preferred).or(modes.first());
            let (width, height) = output.size();
            let is = (width > 0 && height > 0).then_some((width, height, 0));
            let mode = mode
                .map(|mode| (mode.width, mode.height, mode.refresh_mhz))
                .or(is);
            if let Some(mode) = mode {
                (saved.width, saved.height, saved.refresh_mhz) = mode;
                changed.push(name.clone());
            }
        }
        changed
    }

    /// Take an output that is lit into the active set.
    ///
    /// The layout has its real box. `fallback` is for one that is not in it yet.
    fn adopt_output(
        &mut self,
        runtime: &wlr::Runtime,
        id: wlr::OutputId,
        name: String,
        scale: f64,
        fallback: icedtea_contract::Rectangle,
    ) {
        // A counter and not `outputs.len()`, which would hand out an index again
        // that someone still knows an output by (review finding M2).
        let index = self.next_output_index;
        self.next_output_index += 1;
        let geometry = runtime
            .output_layout_box(id)
            .map_or(fallback, |(x, y, width, height)| {
                icedtea_contract::Rectangle {
                    x,
                    y,
                    width,
                    height,
                }
            });
        // wlroots moves one that it was not told a place of whenever another one is placed.
        // And one that was disabled is not in the layout, see `tell_outputs`.
        let _ = runtime.set_output_position(id, geometry.x, geometry.y);
        self.create_output(index, geometry);
        self.arrangement.learn(&self.config.displays);
        self.arrangement
            .add(&name, (geometry.width, geometry.height));
        if let Some(surface) = self.outputs.get_mut(&index) {
            surface.name = name;
            surface.scale = scale;
        }
        self.off_outputs.remove(&id);
        self.output_ids.insert(id, index);
        // Nothing else asks for the first frame of one that has nothing to draw
        // (review finding I1).
        let _ = runtime.schedule_frame(id);
    }

    /// Have the desktop follow the outputs that wlroots has moved, as another one is wider now.
    fn follow_moved_outputs(&mut self) {
        if !std::mem::take(&mut self.outputs_moved) {
            return;
        }
        let Some(runtime) = self.wayland.runtime().cloned() else {
            return;
        };
        if self.place_outputs(&runtime) {
            self.fit_outputs();
        }
        self.tell_outputs(&runtime);
    }

    /// Have everything on the desktop fit the outputs there are now, once those are in place.
    fn settle_outputs(&mut self, runtime: &wlr::Runtime) {
        self.place_outputs(runtime);
        self.fit_outputs();
        self.tell_outputs(runtime);
    }

    /// Have everything on the desktop fit the outputs as they are.
    fn fit_outputs(&mut self) {
        // A panel that comes here takes its space before the windows do.
        self.resolve_orphaned_layers();
        self.arrange_layers();
        self.sync_wallpaper_nodes();
        self.sync_scene();
        self.emit_pending();
    }

    /// The largest output scale the compositor will honour. Real HiDPI outputs
    /// top out around 3×; 16 is a generous ceiling that still keeps every
    /// derived quantity — notably `96 * scale` in [`export_x11_dpi`] and
    /// wlroots' scale-driven buffer sizing — far from any integer overflow, so a
    /// corrupted persisted `DisplayConfig.scale` or a hostile test value cannot
    /// blow up the DPI publish (review finding #8).
    const MAX_OUTPUT_SCALE: f64 = 16.0;

    /// Clamp a persisted/echoed-back display scale to something wlroots can
    /// use (review finding #12). A `DisplayConfig.scale` that is `<= 0` or
    /// non-finite (NaN/inf) would produce degenerate output geometry or push
    /// the whole apply into its error fallback; any such value falls back to
    /// `1.0`. An absurdly large but finite value (review finding #8) is capped
    /// at [`MAX_OUTPUT_SCALE`] rather than allowed to overflow downstream integer
    /// math. Mirrors the identical guard the settings `head_rect` path uses.
    fn guarded_scale(scale: f64) -> f32 {
        if scale.is_finite() && scale > 0.0 {
            scale.min(Self::MAX_OUTPUT_SCALE) as f32
        } else {
            1.0
        }
    }

    /// Map a persisted `DisplayConfig::transform` (the `wl_output_transform`
    /// integer, 0-7) to a [`wlr::Transform`]. Any out-of-range value falls
    /// back to `Normal`, matching wlroots' own read-back behavior.
    fn transform_from_i32(value: i32) -> wlr::Transform {
        match value {
            1 => wlr::Transform::R90,
            2 => wlr::Transform::R180,
            3 => wlr::Transform::R270,
            4 => wlr::Transform::Flipped,
            5 => wlr::Transform::Flipped90,
            6 => wlr::Transform::Flipped180,
            7 => wlr::Transform::Flipped270,
            _ => wlr::Transform::Normal,
        }
    }

    /// The inverse of [`Self::transform_from_i32`]: a committed
    /// [`wlr::Transform`] back to the `wl_output_transform` integer stored in
    /// a `DisplayConfig`.
    fn transform_to_i32(transform: wlr::Transform) -> i32 {
        match transform {
            wlr::Transform::Normal => 0,
            wlr::Transform::R90 => 1,
            wlr::Transform::R180 => 2,
            wlr::Transform::R270 => 3,
            wlr::Transform::Flipped => 4,
            wlr::Transform::Flipped90 => 5,
            wlr::Transform::Flipped180 => 6,
            wlr::Transform::Flipped270 => 7,
            // `wlr::Transform` (M5's `geom::Transform`) is `#[non_exhaustive]`;
            // any future variant maps to Normal (0) rather than blocking the build.
            _ => 0,
        }
    }

    /// Take an output that is off, and is to stay so, out of the active set, and
    /// record why it is off. Its windows go to one that is on.
    fn output_went_off(&mut self, id: wlr::OutputId, name: String, why: OffReason) {
        let index = self.output_ids.remove(&id);
        let dead = index.and_then(|index| self.outputs.remove(&index));
        let told = dead.as_ref().map_or((0, 0), OutputSurface::told_at);
        self.off_outputs.insert(id, OffOutput { name, why, told });
        self.stand_in.retain(|other| *other != id);
        self.forget_commits(id);
        if let Some(dead) = dead {
            self.output_is_gone(&dead);
        }
    }

    /// The commit-observation record covers exactly the live set: drop the entries
    /// of an output that left it rather than leaking them.
    fn forget_commits(&mut self, id: wlr::OutputId) {
        self.last_commit.remove(&id);
        self.last_damage.remove(&id);
        self.last_request.remove(&id);
        self.commit_log.retain(|(oid, _)| *oid != id);
        self.damage_log.retain(|(oid, _)| *oid != id);
    }

    /// Light an output that is off while there is no other, as on a laptop that was
    /// undocked: one that was powered off, or else one that could not be switched on
    /// before, or else one that the user disabled. That last one goes off again once
    /// there is another. What is saved for it stays as it is.
    ///
    /// Nothing tells when all outputs were announced. But those that are there at
    /// the start, or that come or go together, do so in one turn of the loop, and
    /// this is called at the end of each. If none can be lit it is tried again for as
    /// long as that is so: the user has no other way to get their screen back.
    fn settle_stand_in(&mut self) {
        let now = std::time::Instant::now();
        let waited = self.relight.filter(|(at, _)| now >= *at);
        if !std::mem::take(&mut self.outputs_changed) && waited.is_none() {
            return;
        }
        self.relight = None;
        let Some(runtime) = self.wayland.runtime().cloned() else {
            return;
        };
        if !self.stand_in.is_empty() && self.outputs.len() > 1 {
            let mut has_failed = false;
            for id in self.stand_in.clone() {
                if self.outputs.len() < 2 {
                    break;
                }
                let index = self.output_ids.get(&id);
                let name = index.and_then(|index| self.outputs.get(index).map(|o| o.name.clone()));
                match (self.disable_output(&runtime, id), name) {
                    (Some(Ok(())), Some(name)) => {
                        tracing::info!(%name, "another output is on; switching off the disabled one");
                        self.output_went_off(id, name, OffReason::Disabled);
                        self.settle_outputs(&runtime);
                    }
                    // It is on, and still not to be.
                    (Some(Err(err)), _) => {
                        tracing::error!(%err, "cannot switch off the output");
                        has_failed = true;
                    }
                    _ => self.stand_in.retain(|other| *other != id),
                }
            }
            if has_failed {
                self.relight_later(now, waited.map(|(_, delay)| delay));
            }
        } else if self.outputs.is_empty() {
            let mut off: Vec<(OffReason, String, wlr::OutputId)> = self
                .off_outputs
                .iter()
                .map(|(id, off)| (off.why, off.name.clone(), *id))
                .collect();
            off.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
            for (why, name, id) in off {
                match self.light_and_adopt(&runtime, id, &name) {
                    Some(Ok(())) => {
                        tracing::warn!(%name, ?why, "no other output is on; switching this one on");
                        self.stand_in
                            .extend((why == OffReason::Disabled).then_some(id));
                        self.settle_outputs(&runtime);
                        break;
                    }
                    Some(Err(err)) => tracing::error!(%err, %name, "cannot light the output"),
                    None => {}
                }
            }
            if self.outputs.is_empty() && !self.off_outputs.is_empty() {
                self.relight_later(now, waited.map(|(_, delay)| delay));
            }
        }
    }

    /// Switch off an output. `None` if it is gone.
    fn disable_output(&self, runtime: &wlr::Runtime, id: wlr::OutputId) -> Option<wlr::Result<()>> {
        let output = runtime.output(id)?;
        Some(match self.cannot_disable_for_test {
            true => Err(wlr::Error::Operation("not disabled, for a test")),
            false => output.disable(),
        })
    }

    /// Have [`Self::settle_stand_in`] try again, after twice as long as it `waited`.
    fn relight_later(&mut self, now: std::time::Instant, waited: Option<std::time::Duration>) {
        const FIRST: std::time::Duration = std::time::Duration::from_secs(1);
        const LONGEST: std::time::Duration = std::time::Duration::from_secs(30);
        let delay = waited.map_or(FIRST, |waited| (waited * 2).min(LONGEST));
        self.relight = Some((now + delay, delay));
        self.wake_in(delay);
    }

    /// Have the loop turn after that time.
    fn wake_in(&self, delay: std::time::Duration) {
        // Any wakeup makes it.
        let wake = self.config_reload_wake.as_ref();
        if let Some(wake) = wake.and_then(|wake| wake.try_clone().ok()) {
            std::thread::spawn(move || {
                std::thread::sleep(delay);
                crate::backend::wake(&wake);
            });
        }
    }

    /// Light an output that is off and take it in. `None` if it is gone.
    fn light_and_adopt(
        &mut self,
        runtime: &wlr::Runtime,
        id: wlr::OutputId,
        name: &str,
    ) -> Option<wlr::Result<()>> {
        let lit = runtime
            .output(id)
            .map(|output| self.light_output(&output, name))?;
        Some(lit.map(|scale| {
            let fallback = icedtea_contract::Rectangle {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            };
            self.adopt_output(runtime, id, name.to_string(), scale, fallback);
        }))
    }

    /// `wlr` has switched off the last output there is, as a client asked. Light it
    /// again. Returns it if that failed.
    fn relight_output(
        &mut self,
        runtime: &wlr::Runtime,
        index: u32,
        name: &str,
    ) -> Option<wlr::OutputId> {
        let found = self.output_ids.iter().find(|(_, i)| **i == index);
        let id = found.map(|(id, _)| *id)?;
        let lit = runtime
            .output(id)
            .map(|output| self.light_output(&output, name));
        match lit {
            Some(Ok(scale)) => {
                if let Some(surface) = self.outputs.get_mut(&index) {
                    surface.scale = scale;
                    if let Some((x, y, width, height)) = runtime.output_layout_box(id) {
                        surface.geometry = icedtea_contract::Rectangle {
                            x,
                            y,
                            width,
                            height,
                        };
                        surface.usable = surface.geometry;
                    }
                }
                let _ = runtime.schedule_frame(id);
            }
            Some(Err(err)) => {
                tracing::error!(%err, %name, "cannot light the last output again");
                return Some(id);
            }
            None => {}
        }
        None
    }

    /// Whether `head` says anything of its output that is not so already. What is saved, or
    /// known of that, does not count: it need not be what the output is like. Nor does its
    /// place, see [`Arrangement::ask`].
    fn is_news(&self, runtime: &wlr::Runtime, head: &wlr::AppliedHead) -> bool {
        let Some(name) = head.name.as_deref() else {
            return false;
        };
        let Some((index, output)) = self.outputs.iter().find(|(_, o)| o.name == name) else {
            return head.enabled;
        };
        let id = self.output_ids.iter().find(|(_, i)| *i == index);
        // The model has learned of that already. Nothing else tells of a mode or a transform.
        if id.is_some_and(|(id, _)| self.reshaped.contains(id)) {
            return true;
        }
        let is_as_large = id
            .and_then(|(id, _)| runtime.output_layout_box(*id))
            .is_none_or(|(_, _, width, height)| {
                (width, height) == (output.geometry.width, output.geometry.height)
            });
        let is_scaled = (output.scale - f64::from(head.scale)).abs() < 1e-3;
        !(head.enabled && is_as_large && is_scaled)
    }

    /// Whether disabling the active output at `index` right now would strand
    /// the session at zero active outputs (review finding #5): true when no
    /// OTHER output is currently active AND no head in the same atomic apply
    /// (`batch_enables`) is enabling to replace it. `output_configuration_applied`'s
    /// disable branch refuses the disable when this returns true, keeping at
    /// least one output live.
    fn disable_would_strand_session(&self, index: u32, batch_enables: bool) -> bool {
        !batch_enables && !self.outputs.keys().any(|i| *i != index)
    }

    /// Remove and return the [`wlr::OutputId`] of the currently-disabled
    /// output whose connector `name` matches, if the match is UNAMBIGUOUS
    /// (review findings #13/#15). `off_outputs` is keyed by the unique id
    /// with the name as its value, so this is the name->id reverse lookup the
    /// re-enable path in `output_configuration_applied` needs. Keying by id (not
    /// name) is what keeps two unnamed disabled outputs -- both named `""` --
    /// from colliding under a single key and dropping one id permanently
    /// (finding #15, the write side).
    ///
    /// Finding #13 is the read side of that same hazard: if two disabled
    /// outputs share a connector name (both `""`, or a genuine duplicate), a
    /// plain `find` would rehydrate an ARBITRARY one -- `HashMap` iteration
    /// order is unspecified -- and could map the re-enabled head to the WRONG
    /// `OutputId`. So we require exactly one match: on two or more we refuse,
    /// log, and return `None` rather than guess.
    ///
    /// RESIDUAL LIMITATION: while two identically-named disabled outputs
    /// coexist, neither can be re-enabled through this name-keyed path (an
    /// `AppliedHead` carries only a name, no id). This is inherent -- there is
    /// no other key to disambiguate on -- and self-clears once one of them is
    /// unplugged (`destroyed` prunes it) or renamed. The output simply stays in
    /// `off_outputs` until then; it is never lost.
    fn take_disabled_output(&mut self, name: &str) -> Option<wlr::OutputId> {
        let off = self.off_outputs.iter();
        match Self::resolve_unique_disabled(off.map(|(id, off)| (*id, off.name.as_str())), name) {
            DisabledLookup::Unique(oid) => {
                self.off_outputs.remove(&oid);
                Some(oid)
            }
            DisabledLookup::Ambiguous => {
                tracing::warn!(
                    name,
                    "ambiguous re-enable: multiple disabled outputs share this connector name; refusing to rehydrate to avoid mapping the wrong output id"
                );
                None
            }
            DisabledLookup::None => None,
        }
    }

    /// Pure name->id resolution behind [`Self::take_disabled_output`] (review
    /// finding #13): return the SOLE id whose stored name equals `name`, or a
    /// non-`Unique` verdict when there is no match or the match is ambiguous
    /// (two+ ids share the name). Generic over the id type so it can be unit
    /// tested without a [`wlr::OutputId`], which cannot be constructed outside
    /// the wlr crate.
    fn resolve_unique_disabled<'a, K: Copy>(
        disabled: impl IntoIterator<Item = (K, &'a str)>,
        name: &str,
    ) -> DisabledLookup<K> {
        let mut matches = disabled
            .into_iter()
            .filter(|(_, n)| *n == name)
            .map(|(id, _)| id);
        let Some(first) = matches.next() else {
            return DisabledLookup::None;
        };
        if matches.next().is_some() {
            DisabledLookup::Ambiguous
        } else {
            DisabledLookup::Unique(first)
        }
    }

    /// Upsert each named [`wlr::AppliedHead`] into `self.config.displays`,
    /// keyed by connector name: an existing entry with the same name is
    /// replaced in place (preserving order), an unseen name is appended. This
    /// is the in-memory half of persistence; [`Self::spawn_config_save`]
    /// writes the result to redb. Heads with no name are skipped -- there is
    /// no stable key to store them under.
    fn upsert_displays_from_heads(&mut self, heads: &[wlr::AppliedHead]) {
        for head in heads {
            let Some(name) = head.name.as_deref() else {
                continue;
            };
            let saved = self.config.displays.iter_mut().find(|d| d.name == name);
            // One that is off has neither mode nor place. What it had is for when it
            // is enabled.
            if let Some(saved) = saved
                && !head.enabled
            {
                saved.enabled = false;
                continue;
            }
            // What it has now is not the user's choice if theirs is yet to be read: see
            // `keep_changed_displays`.
            let has_mode = head.enabled || self.displays_loaded;
            let mut entry = icedtea_registry_schema::DisplayConfig {
                name: name.to_string(),
                enabled: head.enabled,
                width: if has_mode { head.width } else { 0 },
                height: if has_mode { head.height } else { 0 },
                refresh_mhz: head.refresh_mhz,
                place: Some((head.x, head.y)),
                scale: head.scale as f64,
                transform: Self::transform_to_i32(head.transform),
            };
            if let Some(existing) = self.config.displays.iter_mut().find(|d| d.name == name) {
                // The same but for its precision is no change.
                if existing.scale as f32 == head.scale {
                    entry.scale = existing.scale;
                }
                *existing = entry;
            } else {
                self.config.displays.push(entry);
            }
        }
    }

    /// Spawn the wallpaper decode worker and wire up the receiving end of
    /// its result channel. The one and only caller in a real boot is
    /// `run()`; tests that want to exercise the exact wake-pipe path a real
    /// boot takes call this too, rather than `render::spawn_wallpaper_decode`
    /// directly.
    ///
    /// Mirrors `spawn_config_reload`'s wake-pipe handling exactly (review
    /// finding C1): the worker thread is handed a `try_clone`d copy of
    /// `self.wallpaper_wake`, never the original. Before this fix, callers
    /// passed the wake pipe's only write half straight into the worker
    /// thread by value; it dropped the moment that (one-shot, exits after
    /// its single send) thread ended, leaving the registered read end with a
    /// permanent `EPOLLHUP` on libwayland's level-triggered loop for the
    /// rest of the process's life -- `fd_ready`'s wallpaper arm firing, and
    /// `drain_wallpaper` re-entering its (now also fixed, see M4)
    /// "disconnected" arm, on every single turn forever. Keeping the
    /// original alive on `State` (`set_wallpaper_wake`, called once at boot)
    /// closes that off the same way `config_reload_wake` already does for
    /// its own channel.
    pub fn spawn_wallpaper(&mut self, path: Option<String>) {
        let wake = self
            .wallpaper_wake
            .as_ref()
            .and_then(|w| w.try_clone().ok());
        let rx = crate::render::spawn_wallpaper_decode(path, wake);
        self.wallpaper_rx = Some(rx);
    }

    /// The wallpaper the current config resolves to, through the boot path's
    /// fallback chain (configured -> `ICEDTEA_DEFAULT_WALLPAPER` -> installed
    /// default -> none). Used by the reload path so a changed config is
    /// compared and spawned on the *resolved* value, not the raw
    /// `Appearance.wallpaper`.
    fn resolved_wallpaper(&self) -> Option<String> {
        crate::resolve_wallpaper(
            self.config.appearance.wallpaper.as_deref(),
            std::env::var_os("ICEDTEA_DEFAULT_WALLPAPER").as_deref(),
            std::path::Path::new(crate::DEFAULT_WALLPAPER_PATH),
        )
    }

    /// Central dispatcher for every [`crate::dbus::DbCommand`] received from
    /// the D-Bus service thread (see `dbus.rs`'s module doc for the
    /// threading model). Mirrors `apply_action`'s shape: `?`-propagates a
    /// failed precondition as `None` (skipping the trailing
    /// `emit_pending()`, which would be a no-op anyway since nothing queued
    /// on a failed mutation), `Some(())` on success.
    ///
    /// `ReloadConfig` is the one arm that doesn't mutate anything itself:
    /// per this task's threading requirement, the redb I/O + JSON parse
    /// must never block the render loop, so this spawns a worker thread
    /// (see `reload_config_from_disk`'s doc) that loads the config off-loop
    /// and ships the result back over `config_reload_tx`; `drain_config_reload`
    /// is what actually calls `apply_reloaded_config` once the load
    /// finishes. If `config_reload_tx` hasn't been wired yet, this is a
    /// no-op.
    /// The integer scale of the primary output (the lowest model index — the
    /// same output `outputs.keys().min()` picks for single-output placement),
    /// clamped to at least `1`. This is the scale the M4 HiDPI export applies to
    /// X11 uniformly: X11 has no per-window scale, so the compositor targets the
    /// single global (primary-output) scale, exactly as the design's HiDPI
    /// decision spells out. A fractional committed scale is rounded up to the
    /// next integer, since Xwayland is single-integer-scale. `1` when no output
    /// exists yet (nothing to size against).
    pub fn primary_output_scale(&self) -> i32 {
        self.outputs
            .keys()
            .min()
            .and_then(|idx| self.outputs.get(idx))
            // Normalise through `guarded_scale` before the `as i32` cast: a
            // non-finite, non-positive, or absurdly large `surface.scale` (a
            // corrupted persisted value, or a hostile test scale) would
            // otherwise saturate the cast to `i32::MAX` and overflow
            // `96 * scale` in `export_x11_dpi` (review finding #8). The guard
            // yields a finite value in `[1, MAX_OUTPUT_SCALE]`.
            .map(|o| (Self::guarded_scale(o.scale) as f64).ceil().max(1.0) as i32)
            .unwrap_or(1)
    }

    /// Publish the X11 HiDPI hint: set `Xft.dpi = 96 * scale` in the root
    /// window's `RESOURCE_MANAGER` property on the compositor's own Xwayland, so
    /// X11 toolkits (GTK/Qt read this the way `xrdb` merges it) size fonts and
    /// UI for the output scale. wlroots' `xwm` does not set `RESOURCE_MANAGER`
    /// and there is no `wlr` API for it, so — like a real desktop session — the
    /// compositor connects to its own X server as an ordinary client and sets
    /// the property itself.
    ///
    /// Best-effort and fire-and-forget on a detached thread: a slow or refused
    /// X connection must never block the compositor loop, and a failure only
    /// costs X11 apps a correct DPI (they fall back to 96), never correctness of
    /// the Wayland session. `display` is the `:N` just made valid by `ready`.
    ///
    /// HiDPI scope (design "HiDPI is fundamentally limited for X11"): this DPI
    /// hint is how DPI-aware X11 toolkits scale under the single global integer
    /// scale. Buffer-upscaling a *DPI-unaware* X11 client's surface to the
    /// output scale would need scene-node scaling of a `wlr_scene_tree`, which
    /// wlroots' scene graph does not offer for surface trees (only
    /// `wlr_scene_buffer` dest-size), so it is a documented follow-up, not done
    /// here. Mixed-DPI multi-monitor for X11 is the same known wlroots limit.
    /// Publish `DISPLAY` and the X11 cursor hints into the process environment,
    /// for session children (real or test-spawned) that inherit it. Called once,
    /// from the *pre-thread* boot window — in production before the D-Bus and
    /// wallpaper threads spawn, and in the harness before its boot handshake —
    /// so the `set_var`s never race a concurrent `getenv` on another thread
    /// (review finding #5). The lazy Xwayland manager reserves its display socket
    /// at `create_xwayland` time, so `display_name` is already known here, well
    /// before the first client triggers the actual Xwayland start.
    ///
    /// A theme the session already exported is respected; an absent one gets a
    /// sane `default` so X11 apps never fall back to the tiny bitmap core-X
    /// cursor. `XCURSOR_SIZE` is deliberately *not* forced here: the output scale
    /// is unknown at boot, and forcing a fixed `24` would both lose HiDPI sizing
    /// and (since the env var outranks the X resource in Xcursor's lookup)
    /// override the scale-aware `Xcursor.size` that `export_x11_dpi` writes to
    /// the root `RESOURCE_MANAGER` once the scale is known. A session that
    /// explicitly exported `XCURSOR_SIZE` still wins, exactly as intended.
    pub fn publish_xwayland_env(display_name: Option<&str>) {
        let Some(name) = display_name else { return };
        // SAFETY (icedtea unsafe exception (c)): every caller runs in the
        // pre-thread boot window (production `run`) or before the harness boot
        // handshake, so nothing else in the process is reading or writing the
        // environment concurrently — the same guarantee the `WAYLAND_DISPLAY`
        // write next to the production call site relies on.
        unsafe {
            std::env::set_var("DISPLAY", name);
        }
        if std::env::var_os("XCURSOR_THEME").is_none() {
            unsafe { std::env::set_var("XCURSOR_THEME", "default") };
        }
    }

    fn export_x11_dpi(display_name: String, scale: i32) {
        // `scale` arrives already clamped from `primary_output_scale`, but keep
        // the multiply saturating as defense in depth so no future caller can
        // overflow it (review finding #8) — the dev/test profile builds with
        // overflow-checks on, where a plain `96 * scale` would panic in this
        // detached thread and silently drop the DPI publish.
        let scale = scale.max(1);
        let dpi = 96i32.saturating_mul(scale);
        // The X11 cursor size that scales with the output (review finding #4):
        // the conventional logical 24 times the integer scale, published as the
        // `Xcursor.size` resource rather than the `XCURSOR_SIZE` env var so it is
        // an X-property write with no getenv/setenv race, and so a session's own
        // `XCURSOR_SIZE` (which outranks the resource in Xcursor's lookup) still
        // wins where it was set.
        let cursor_size = 24i32.saturating_mul(scale);
        // Stamp this export with a dispatch-order generation. `export_x11_dpi` is
        // only ever called from the compositor thread (`xwayland_ready` and the
        // test-only scale command, both on the event loop), so `fetch_add` here
        // orders exports by the order their scales were set — which the detached
        // threads below then race for the lock in *some* order (review finding
        // #5). Serializing the writes is not enough: a Mutex makes each publish
        // atomic but does not stop an older scale's thread from acquiring the lock
        // last and clobbering a newer one. The generation lets the loser skip.
        static NEXT_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let generation = NEXT_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::thread::spawn(move || {
            use std::sync::atomic::Ordering;
            use x11rb::connection::Connection as _;
            use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, PropMode};
            use x11rb::wrapper::ConnectionExt as _;

            // Serialize the connect→write→sync→disconnect against any other
            // in-flight DPI export: each export runs on its own detached thread
            // with its own X connection, and without this two overlapping
            // publishes could interleave on the server. The lock keeps each
            // publish atomic; the generation below keeps the *last dispatched*
            // scale winning regardless of lock-acquisition order.
            static DPI_EXPORT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
            // The highest generation that has committed a write; a thread whose
            // generation is older than this arrives after a newer scale already
            // won and must not overwrite it with stale values.
            static LAST_WRITTEN_GEN: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            let _serialized = DPI_EXPORT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            // `generation + 1` so a genuine gen 0 can still clear the initial 0.
            if generation + 1 < LAST_WRITTEN_GEN.load(Ordering::Relaxed) {
                return;
            }

            let (conn, screen_num) = match x11rb::connect(Some(&display_name)) {
                Ok(pair) => pair,
                Err(err) => {
                    tracing::warn!(?err, name = %display_name, "could not connect to Xwayland to set Xft.dpi");
                    return;
                }
            };
            let root = conn.setup().roots[screen_num].root;
            // `RESOURCE_MANAGER` is the conventional xrdb database, a `STRING`
            // property of xrdb-style `name:\tvalue\n` lines on the root window.
            // Both hints scale with the output: `Xft.dpi` for fonts/UI, and
            // `Xcursor.size` so an Xcursor-reading X11 app draws its pointer at
            // the right device size on a HiDPI monitor (review finding #4).
            let value = format!("Xft.dpi:\t{dpi}\nXcursor.size:\t{cursor_size}\n");
            if let Err(err) = conn.change_property8(
                PropMode::REPLACE,
                root,
                AtomEnum::RESOURCE_MANAGER,
                AtomEnum::STRING,
                value.as_bytes(),
            ) {
                tracing::warn!(?err, "could not set RESOURCE_MANAGER Xft.dpi on the X root");
                return;
            }
            // The write landed: record this generation so any older in-flight
            // export skips rather than clobbering it (review finding #5).
            LAST_WRITTEN_GEN.fetch_max(generation + 1, Ordering::Relaxed);
            // A synchronous round-trip (rather than a bare `flush`) before the
            // connection is dropped: the change request must be fully processed
            // by the X server before this client disconnects, or the server can
            // discard the still-buffered request when the socket closes. Reading
            // back the input focus is a cheap request whose reply cannot arrive
            // until everything queued ahead of it — the property change — has
            // been handled.
            match conn.get_input_focus() {
                Ok(cookie) => {
                    if let Err(err) = cookie.reply() {
                        tracing::warn!(
                            ?err,
                            "RESOURCE_MANAGER change may not have reached Xwayland"
                        );
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        ?err,
                        "could not sync the RESOURCE_MANAGER change to Xwayland"
                    );
                }
            }
        });
    }

    /// Override the `.desktop` scan roots `handle_command`'s `SpawnApp`
    /// arm resolves app ids against. Production never calls this (the
    /// `State::new` XDG default stands); tests point it at a temp dir.
    pub fn set_app_dirs(&mut self, dirs: Vec<PathBuf>) {
        self.app_dirs = dirs;
    }

    /// What launching `app_id` takes, from the compositor's own look at the
    /// `.desktop` files under `app_dirs`: [`entry::find`] says which counts,
    /// and only one the Start menu shows and that is installed will do. The
    /// field codes are [stripped](strip_exec_field_codes), so the `Exec` is
    /// ready for `parse_spawn_argv`. `None` for any other id: the `SpawnApp`
    /// caller must then spawn nothing and reply `false`.
    ///
    /// `app_id` comes from the bus. Only a [plain](entry::is_plain_id) one is
    /// looked up, so it cannot name a file outside `app_dirs` (`../…`).
    ///
    /// This runs on the main loop, but is bounded: one read per dir (two in
    /// production) of a file of at most [`entry::MAX_ENTRY_BYTES`], and no
    /// directory is listed. If a dir on a hung network file system ever stalls
    /// it, the answer is an index read by a worker thread, not a cache here.
    fn lookup_app_exec(&self, app_id: &str) -> Option<LaunchEntry> {
        if !entry::is_plain_id(app_id) {
            return None;
        }
        let (_, entry) = entry::find(app_id, &self.app_dirs)?;
        (entry.shown() && entry.launchable()).then(|| LaunchEntry {
            exec: strip_exec_field_codes(&entry.exec),
            terminal: entry.terminal,
        })
    }

    /// The program and arguments that launch `entry`: its own, or the
    /// configured terminal's (`behavior.terminal`) with its own after them.
    /// Every word stays one argument; no shell reads any of it.
    fn launch_argv(&self, entry: &LaunchEntry) -> Option<(String, Vec<String>)> {
        let (program, args) = parse_spawn_argv(&entry.exec)?;
        if !entry.terminal {
            return Some((program, args));
        }
        let (terminal, mut words) = terminal_argv(&self.config.behavior.terminal)?;
        words.push(program);
        words.extend(args);
        Some((terminal, words))
    }

    /// What a `spawn:` action's `command` runs. `terminal`, the default
    /// Super+Return's, is the configured terminal and no program's name: on
    /// its own, so without the option that takes a command.
    fn spawn_argv(&self, command: &str) -> Option<(String, Vec<String>)> {
        if command.trim() != "terminal" {
            return parse_spawn_argv(command);
        }
        let (terminal, mut words) = terminal_argv(&self.config.behavior.terminal)?;
        let takes_command = |word: &String| matches!(word.as_str(), "-e" | "-x" | "--");
        if words.last().is_some_and(takes_command) {
            words.pop();
        }
        Some((terminal, words))
    }

    pub fn handle_command(&mut self, cmd: crate::dbus::DbCommand) -> Option<()> {
        use crate::dbus::DbCommand;
        match cmd {
            DbCommand::Focus(id) => {
                let previous = self.focused_id();
                self.window_manager.focus(id)?;
                // Re-review finding Important-1: an explicit toplevel-focus
                // assertion -- see `release_layer_focus`'s own doc. Round-2
                // finding Important-2: after the `?`, not before -- `id`
                // can name a stale/unknown window (this arm is reachable
                // from a D-Bus caller with a wire id this compositor never
                // heard of), and an early return must leave `layer_focus`
                // exactly as it was, not silently defeat a panel's
                // keyboard grab for a focus assertion that never actually
                // happened.
                self.release_layer_focus();
                self.sync_focus_change(previous);
                self.bring_forward(id);
            }
            DbCommand::Close(id) => self.request_close(id),
            DbCommand::Minimize(id, value) => {
                self.set_minimized_and_reconcile(id, value)?;
                self.dismiss_popups_of_hidden_roots();
            }
            DbCommand::Maximize(id, value) => self.set_maximized_target(id, value)?,
            DbCommand::Fullscreen(id, value) => self.set_fullscreen_target(id, value)?,
            DbCommand::SetWorkspace(id) => {
                self.switch_workspace(id)?;
                self.dismiss_popups_of_hidden_roots();
            }
            DbCommand::MoveToWorkspace(id, workspace) => {
                self.move_to_workspace(id, workspace)?;
                self.dismiss_popups_of_hidden_roots();
            }
            DbCommand::GetState(reply_tx) => {
                let mut snapshot = self.window_manager.snapshot();
                // The model snapshot carries no input state, so fill the
                // indicator fields here from the live runtime. No runtime
                // (every model-only unit test) reads as inactive / no
                // layout / uninhibited, matching the defaults.
                snapshot.ime_active = self
                    .wayland
                    .runtime()
                    .map(|rt| rt.input_method_active())
                    .unwrap_or(false);
                snapshot.keyboard_layout = self.keyboard_layout_name();
                // Any change since is told of after this turn.
                snapshot.shortcuts_inhibited = self.told_inhibited;
                // M7 input mirrors live on `State` (the window model has no
                // runtime to read them from -- see `snapshot()`'s own doc).
                // Pure reads: no model mutation happens here, so the early
                // return below (skipping the unconditional `emit_pending()`)
                // stays correct.
                snapshot.cursor_visible = self.cursor_visible;
                snapshot.cursor_pos = self.cursor_pos;
                snapshot.touch_active = self.touch_active;
                let _ = reply_tx.send(snapshot); // No model mutation happened; nothing new to flush. Return
                // early so the unconditional `emit_pending()` below (a
                // no-op here, but let's not rely on that) stays meaningful
                // for every other arm.
                return Some(());
            }
            DbCommand::ReloadConfig => {
                self.spawn_config_reload();
                return Some(());
            }
            DbCommand::Quit(until, reply) if until.left().is_some() => {
                self.quitting = true;
                let _ = reply.send(());
            }
            DbCommand::Quit(..) => {
                tracing::warn!("not logging out, as that was asked for long ago");
            }
            DbCommand::SpawnApp { app_id, reply } => {
                // SECURITY (hardening rationale, see `apply_action`'s doc):
                // the raw `"spawn"` action execs a caller-supplied command
                // string and must NEVER be wired to a D-Bus passthrough --
                // that would be a remote code-execution path. This arm takes
                // only an app id and resolves it against the compositor's
                // OWN index copy (`lookup_app_exec`): no argv crosses the
                // bus, and the exec goes through exactly the same direct
                // (no-shell) `parse_spawn_argv` + `Command::spawn` path as a
                // config keybinding. An unknown id or an unparseable `Exec`
                // replies `false` having spawned nothing.
                let ok = match self.lookup_app_exec(&app_id) {
                    Some(entry) => match self.launch_argv(&entry) {
                        Some((program, args)) => match spawn_reaped(&program, &args) {
                            Ok(()) => true,
                            Err(e) => {
                                tracing::warn!(%app_id, program = %program, %e, "SpawnApp: spawn failed");
                                false
                            }
                        },
                        None => {
                            tracing::warn!(
                                %app_id,
                                "SpawnApp: unparseable Exec or terminal; spawning nothing"
                            );
                            false
                        }
                    },
                    None => {
                        tracing::warn!(
                            %app_id,
                            "SpawnApp: unknown or hidden app id; spawning nothing"
                        );
                        false
                    }
                };
                let _ = reply.send(ok);
                return Some(());
            }
            DbCommand::InjectTouchDown {
                x,
                y,
                id,
                time_msec,
                reply,
            } => {
                let serial = self
                    .wayland
                    .runtime()
                    .and_then(|rt| rt.inject_touch_down(x, y, id, time_msec));
                // M7: the inject path performs no `SeatHandler::touch_down`
                // (only real hardware input emits it), so the arm refreshes
                // the mirror itself -- exactly what that handler would have
                // established (a minted down means a live point).
                self.refresh_touch_active();
                let _ = reply.send(serial);
                return Some(());
            }
            DbCommand::InjectTouchMotion {
                x,
                y,
                id,
                time_msec,
                reply,
            } => {
                if let Some(rt) = self.wayland.runtime() {
                    rt.inject_touch_motion(x, y, id, time_msec);
                }
                self.refresh_touch_active();
                let _ = reply.send(());
                return Some(());
            }
            DbCommand::InjectTouchUp {
                id,
                time_msec,
                reply,
            } => {
                if let Some(rt) = self.wayland.runtime() {
                    rt.inject_touch_up(id, time_msec);
                }
                // M7: the up removed the point; re-derive (multi-touch may
                // still hold others).
                self.refresh_touch_active();
                let _ = reply.send(());
                return Some(());
            }
            DbCommand::InjectTouchCancel { reply } => {
                // M7, test-only: no wire producer for cancels exists
                // headless (cancels come from hardware), so this calls the
                // real `SeatHandler::touch_cancelled` on the loop thread.
                // The wire cancel to the client is the crate's
                // token-consuming `send_cancel`, which only real hardware
                // input drives -- this clears the consumer mirror only.
                self.touch_cancelled();
                let _ = reply.send(());
                return Some(());
            }
            DbCommand::InjectGesture { began, reply } => {
                // M7, test-only: headless has no gesture hardware, so this
                // calls the real `SeatHandler` notification on the loop
                // thread. The id names no live pointer (nothing could),
                // which is harmless by the handlers' contract.
                if began {
                    self.gesture_began(wlr::GestureId::dangling_nth_for_test(0));
                } else {
                    self.gesture_ended(wlr::GestureId::dangling_nth_for_test(0));
                }
                let _ = reply.send(());
                return Some(());
            }
            DbCommand::InjectSwitchToggle {
                switch_type,
                on,
                reply,
            } => {
                // M7, test-only: headless has no switch hardware, so this
                // feeds the real apply path a hardware-decoded `(type, on)`
                // pair no headless device can produce. The live
                // `switch_toggled` handler resolves the same pair from the
                // runtime aggregate before calling this function, so the
                // hook-driven e2e proves the production fold.
                self.apply_switch_toggle(switch_type, on);
                let _ = reply.send(());
                return Some(());
            }
            DbCommand::DragIconPosition { reply } => {
                let pos = self
                    .wayland
                    .runtime()
                    .and_then(|rt| rt.drag_icon_position());
                let _ = reply.send(pos);
                return Some(());
            }
            DbCommand::HoldsShortcutsBack { reply } => {
                let _ = reply.send(self.shortcuts_inhibited());
                return Some(());
            }
            DbCommand::PopupsDismissed { reply } => {
                let _ = reply.send(self.popups_dismissed);
                return Some(());
            }
            DbCommand::SessionLocked { reply } => {
                let _ = reply.send(self.is_locked());
                return Some(());
            }
            DbCommand::LockScreen { reply } => {
                let _ = reply.send((self.session_locked, self.lock_screen_state()));
                return Some(());
            }
            DbCommand::LockCount { reply } => {
                let _ = reply.send(self.lock_screen.count());
                return Some(());
            }
            DbCommand::OwnLock { expected, reply } => {
                self.expect_own_lock(expected);
                let _ = reply.send(());
                return Some(());
            }
            DbCommand::LockerDamaged(is_damaged) => {
                self.set_locker_damaged(is_damaged);
                return Some(());
            }
            DbCommand::WaylandDisplay { reply } => {
                let _ = reply.send(self.socket.clone());
                return Some(());
            }
            DbCommand::InputMethodActive { reply } => {
                let active = self
                    .wayland
                    .runtime()
                    .map(|rt| rt.input_method_active())
                    .unwrap_or(false);
                let _ = reply.send(active);
                return Some(());
            }
            DbCommand::CursorPosition { reply } => {
                let pos = self
                    .wayland
                    .runtime()
                    .map(|rt| rt.cursor_position())
                    .unwrap_or((0.0, 0.0));
                let _ = reply.send(pos);
                return Some(());
            }
            DbCommand::InputPopupPosition { reply } => {
                // The scene position of any currently-placed candidate popup.
                // `None` when none is placed, when the node went stale, or
                // before the runtime is attached.
                let pos = self.wayland.runtime().and_then(|rt| {
                    self.first_input_popup_node()
                        .and_then(|node| rt.node_position(node))
                });
                let _ = reply.send(pos);
                return Some(());
            }
            DbCommand::InputPopupNode { reply } => {
                // The node itself (not its position) behind the
                // `InputPopupPosition` oracle: the first tracked popup's node.
                // Captured while placed, it lets a test assert the node is
                // destroyed — not merely unrecorded — after teardown.
                let node = self.first_input_popup_node();
                let _ = reply.send(node);
                return Some(());
            }
            DbCommand::SceneNodePosition { node, reply } => {
                let pos = self.wayland.runtime().and_then(|rt| rt.node_position(node));
                let _ = reply.send(pos);
                return Some(());
            }
            DbCommand::PreeditOverlay { reply } => {
                // The overlay's own placement record: `Some` while composing
                // text is shown, `None` once every hide path cleared it.
                let pos = self.preedit_overlay.as_ref().map(|o| o.position);
                let _ = reply.send(pos);
                return Some(());
            }
            DbCommand::CursorShape { reply } => {
                // Load-bearing since wlr 0.20.26: read the crate's own
                // record of what it handed wlroots (`None` = the default
                // `left_ptr`), not a compositor-side mirror. Deleting the
                // `rt.set_cursor_shape` call in `request_set_shape` now
                // genuinely makes this read back `"Default"`.
                let shape = self
                    .wayland
                    .runtime()
                    .and_then(|rt| rt.cursor_shape())
                    .map(|s| format!("{s:?}"))
                    .unwrap_or_else(|| format!("{:?}", wlr::CursorShape::Default));
                let _ = reply.send(shape);
                return Some(());
            }
            DbCommand::OutputSize { reply } => {
                // The lowest-index output, which is the only one the headless
                // harness ever has -- and `geometry`, deliberately, not
                // `usable`: this answers "how big is the screen", and a
                // caller that wanted the space windows may occupy would be
                // asking a different question (see `OutputSurface::usable`).
                let geo = self.lowest_index_output_geometry();
                let _ = reply.send(geo);
                return Some(());
            }
            DbCommand::XwaylandDisplay { reply } => {
                // Read live from the runtime rather than the `xwayland_display`
                // field: with lazy start the manager reserves its display
                // socket (and sets `display_name`) at `create_xwayland` time,
                // well before `ready` fires -- so this answers before the
                // stored-on-`ready` field would, which is what lets the test
                // read `DISPLAY` and connect the very client whose connection
                // triggers the lazy `Xwayland` start.
                let name = self
                    .wayland
                    .runtime()
                    .and_then(|rt| rt.xwayland_display_name());
                let _ = reply.send(name);
                return Some(());
            }
            DbCommand::XwaylandReady { reply } => {
                // `xwayland_display` is set only in `xwayland_ready`, so its
                // presence is the readiness signal — the crate has started the
                // lazy Xwayland and wired the seat (selection/DND bridge armed).
                let _ = reply.send(self.xwayland_display.is_some());
                return Some(());
            }
            DbCommand::XwaylandOverrideRedirect { reply } => {
                // Report each tracked OR pop-up's *real* scene state, so the
                // test asserts against the live scene rather than the
                // compositor's own bookkeeping.
                let mut out = Vec::new();
                if let Some(rt) = self.wayland.runtime() {
                    for &sid in self.override_redirect.keys() {
                        let position = rt
                            .xwayland_surface_scene_position(sid)
                            .unwrap_or((i32::MIN, i32::MIN));
                        let above_toplevel =
                            rt.xwayland_surface_scene_parent_band(sid) == Some(wlr::Band::Top);
                        let keyboard_focused =
                            rt.xwayland_surface_has_keyboard_focus(sid).unwrap_or(false);
                        out.push(crate::dbus::OverrideRedirectProbe {
                            position,
                            above_toplevel,
                            keyboard_focused,
                        });
                    }
                }
                let _ = reply.send(out);
                return Some(());
            }
            DbCommand::SetOutputScaleForTest { scale, reply } => {
                // Record the scale on the primary output (the lowest model
                // index, the one `primary_output_scale` reads). `recorded` is
                // `false` when no output exists yet (review finding #11): the
                // reply lets the harness poll until one does, rather than
                // silently dropping the scale but acking success.
                let Some(&idx) = self.outputs.keys().min() else {
                    let _ = reply.send(false);
                    return Some(());
                };
                // Guard the stored scale exactly as the production
                // config-apply path does (review finding #8): a non-finite,
                // non-positive, or absurdly large test value is normalised
                // rather than stored raw and left to overflow the DPI math.
                let guarded = Self::guarded_scale(scale);
                if let Some(surface) = self.outputs.get_mut(&idx) {
                    surface.scale = guarded as f64;
                }
                // If Xwayland is already `ready`, re-publish the DPI hint
                // immediately so a test that raises the scale after boot
                // observes the new `Xft.dpi`; a test that raises it before the
                // first X connection instead has `ready` pick it up.
                if let Some(display) = self.xwayland_display.clone() {
                    Self::export_x11_dpi(display, self.primary_output_scale());
                }
                match self.wlr_output_id_for(idx) {
                    // A live output backs this index: defer the ack to
                    // `frame` (see `pending_test_action`'s doc), which
                    // pushes `guarded` onto the *real* `wlr::Output` -- the
                    // model mirror this branch just wrote is not itself what
                    // the fractional-scale protocol's auto-sent
                    // `preferred_scale` reads from.
                    Some(oid) => {
                        if self.pending_test_action.is_some() {
                            tracing::warn!(
                                "SetOutputScaleForTest: overwriting outstanding test action (single-shot slot)"
                            );
                        }
                        self.pending_test_action = Some(TestAction::Scale(oid, guarded, reply));
                    }
                    // No live output backs this index -- a `State` built
                    // straight through `State::new` with no `wlr::Runtime`
                    // attached, as unit tests do. Nothing to defer onto, so
                    // ack immediately exactly as before this deferred path
                    // existed.
                    None => {
                        let _ = reply.send(true);
                    }
                }
                return Some(());
            }
            DbCommand::MoveOutputCursorForTest { x, y, reply } => {
                // Loop-thread arming for the damage round-trip test: clear
                // past damage, kick the frame clock everywhere (the kick is
                // load-bearing -- nothing else schedules a frame this late in
                // a run), and stash the move for the next `frame`, which owns
                // the only live `&wlr::Output` a cursor can be created on.
                // The reply waits for that frame (see `frame`), so a missing
                // frame surfaces as a loud receive-timeout in the test rather
                // than a silent ack here.
                //
                // The clear runs after the `runtime()` borrow below: with no
                // runtime attached no frame will ever arrive to run the
                // move on, so -- mirroring the scale arm -- reply
                // immediately (`moved: false`) without clearing the live
                // maps and without stashing, rather than leaving a probe
                // that can never run.
                let kicked = match self.wayland.runtime() {
                    Some(rt) => rt.schedule_frame_all(),
                    None => {
                        let _ = reply.send(crate::dbus::DamageProbeReport {
                            moved: false,
                            kicked: 0,
                            frames: self.frames,
                            commits: self.commit_log.len(),
                        });
                        return Some(());
                    }
                };
                self.last_damage.clear();
                if self.pending_test_action.is_some() {
                    tracing::warn!(
                        "MoveOutputCursorForTest: overwriting outstanding test action (single-shot slot)"
                    );
                }
                self.pending_test_action = Some(TestAction::CursorMove {
                    x,
                    y,
                    kicked,
                    reply,
                });
                return Some(());
            }
            DbCommand::EmitRequestStateForTest { reply } => {
                // Loop-thread arming for the request-state round-trip test:
                // clear past requests so the surviving `last_request` entry
                // can only be the stimulus delivery (the same clear the
                // damage arm runs on `last_damage`), kick the frame clock
                // everywhere so a frame arrives to run the emission on, and
                // stash the reply for the next `frame`, which owns the only
                // live `&wlr::Output` a transaction can be staged on. The
                // reply waits for that frame, so a missing frame surfaces
                // as a loud receive-timeout in the test rather than a
                // silent ack here. With no runtime attached no frame will
                // ever arrive, so -- mirroring the scale arm -- bail out
                // before the clear and without stashing, rather than
                // leaving a probe that can never run. No immediate reply is
                // possible here (unlike the cursor arm):
                // `RequestStateProbeReport` needs the emitting output's
                // `wlr::OutputId`, which nothing outside the `wlr` crate can
                // construct, and with no runtime attached no live id exists
                // either -- so this degrades to a loud warn (plus the
                // harness's existing receive-timeout), never a silent stash.
                // The report struct itself lives in `dbus.rs`, so no shape
                // change is made here.
                let kicked = match self.wayland.runtime() {
                    Some(rt) => rt.schedule_frame_all(),
                    None => {
                        tracing::warn!(
                            "EmitRequestStateForTest: no runtime; request-state emission skipped"
                        );
                        return Some(());
                    }
                };
                // A 0 kick means no frame will arrive to run the stashed
                // emission on, so the test's reply waits on a
                // receive-timeout: loud here, not silent. (`kicked` still
                // rides along in the report for the harness to assert on --
                // that struct lives in `dbus.rs`, another agent's file.)
                if kicked == 0 {
                    tracing::warn!(
                        "EmitRequestStateForTest: frame kick reached 0 outputs; no frame will run the emission"
                    );
                }
                self.last_request.clear();
                if self.pending_test_action.is_some() {
                    tracing::warn!(
                        "EmitRequestStateForTest: overwriting outstanding test action (single-shot slot)"
                    );
                }
                self.pending_test_action = Some(TestAction::RequestState { kicked, reply });
                return Some(());
            }
        }
        self.emit_pending();
        Some(())
    }

    /// Switch the active workspace to `workspace`, give it a focused window
    /// if it has a focusable one, and reconcile the scene so only its
    /// windows are visible (review findings I1 and I6).
    pub fn switch_workspace(&mut self, workspace: u32) -> Option<()> {
        if !self.window_manager.set_active_workspace(workspace) {
            return None;
        }
        // Review finding I2, second half: `is_none()` alone let a focus
        // pointer that names an *unfocusable* row (unmapped, or minimized --
        // the same shape, which predates this branch) survive a workspace
        // switch and go on answering `close`/`maximize`/`snap` while the
        // seat correctly refused it. `release_focus` on the unmap path is
        // what stops the unmapped case from arising at all; this is the
        // belt-and-braces re-pick for anything that still slips through.
        let current = self.window_manager.focused_window().map(|w| w.id);
        if current.is_none_or(|id| !self.window_manager.is_visible_id(id)) {
            self.window_manager.refocus_after_hide(workspace);
        }
        // Finding F14: arriving on the workspace answers an attention hint on
        // whatever window is focused there. `WindowManager::focus` clears the
        // hint, but a window that *already* holds its own workspace's focus
        // pointer is never re-focused by the switch (nothing calls `focus`),
        // so exactly the case `focus`'s already-focused branch was written
        // for -- a background window flagged on an inactive workspace -- kept
        // its hint after the user came and looked straight at it.
        if let Some(id) = self.window_manager.focused_window().map(|w| w.id) {
            self.window_manager.clear_attention(id);
        }
        self.sync_scene();
        self.emit_pending();
        Some(())
    }

    /// Move `id` to `workspace`, switch to it, and focus the moved window
    /// there -- leaving the origin workspace focused on whatever it has left.
    ///
    /// Review finding I6: `set_workspace` cleared the origin's focus pointer
    /// and never set the destination's, so after `MoveToWorkspace` the
    /// active workspace had no focused window and the very next
    /// `close`/`fullscreen`/`snap` action silently no-opped.
    pub fn move_to_workspace(&mut self, id: WindowId, workspace: u32) -> Option<()> {
        let origin = self.window_manager.get(id)?.workspace;
        self.window_manager.set_workspace(id, workspace)?;
        if origin != workspace {
            self.window_manager.refocus_after_hide(origin);
        }
        if !self.window_manager.set_active_workspace(workspace) {
            return None;
        }
        self.window_manager.focus(id);
        self.sync_scene();
        Some(())
    }

    /// Get the decoration action for a given window at the specified local coordinates.
    /// Returns the action if the window is focused and not fullscreen, None otherwise.
    /// Note: This gates on focused state (click-to-focus design), not CSD state.
    pub fn decoration_action_for(
        &self,
        id: WindowId,
        local: (i32, i32),
    ) -> Option<crate::decoration::DecorationAction> {
        let w = self.window_manager.get(id)?;
        if !w.focused || w.fullscreen {
            return None;
        }
        Some(crate::decoration::hit_test(w.geometry, local))
    }

    /// Apply a decoration action to a window: Close removes it, Maximize toggles maximized state,
    /// Minimize minimizes, Move would be handled by the input layer (not here).
    pub fn apply_decoration_action(
        &mut self,
        id: WindowId,
        action: crate::decoration::DecorationAction,
    ) {
        use crate::decoration::DecorationAction;
        match action {
            DecorationAction::Close => {
                // Asks the client to close (and lets its own destroy drive
                // the model removal) rather than dropping the model row out
                // from under a still-running client -- see `request_close`.
                self.request_close(id);
            }
            DecorationAction::Maximize => {
                let _ = self.toggle_maximized(id);
            }
            DecorationAction::Minimize => {
                let _ = self.set_minimized_and_reconcile(id, true);
            }
            DecorationAction::Move => {
                // Move is handled by the input layer (pointer drag),
                // not by a discrete window-manager mutation.
            }
            DecorationAction::None => {
                // No action.
            }
        }
        self.emit_pending();
    }

    /// Dispatch a keybinding action string (from `handle_key`, i.e. a config
    /// keybinding). Today this is reachable only from config keybindings --
    /// the D-Bus interface (`dbus.rs`'s `DbCommand`) has no action
    /// passthrough. The `"spawn"` arm in particular must never be wired
    /// into a future D-Bus action passthrough: it execs a program directly
    /// (see `parse_spawn_argv`), and a config-sourced command string
    /// reaching that arm from an untrusted D-Bus caller would be a remote
    /// code-execution path. Returns `None` for unrecognized actions or
    /// when a precondition (no focused window, unknown output, etc.) isn't
    /// met; `Some(())` on success. Always drains pending events on success.
    pub fn apply_action(&mut self, action: &str) -> Option<()> {
        let mut parts = action.splitn(2, ':');
        let base = parts.next()?;
        let arg = parts.next().map(|s| s.to_string());
        match base {
            "close" => {
                let id = self.window_manager.focused_window()?.id;
                self.request_close(id);
            }
            "maximize" => {
                let id = self.window_manager.focused_window()?.id;
                self.toggle_maximized(id)?;
            }
            "fullscreen" => {
                let id = self.window_manager.focused_window()?.id;
                self.toggle_fullscreen(id)?;
            }
            "start_menu" => self.emit(Event::StartMenuRequested),
            "quit" => self.quitting = true,
            // Task 13 threading requirement (binding, carried over from the
            // task-7 threading-model ruling): the redb I/O + JSON parse must
            // never block the render loop, for the keybinding-triggered
            // reload just as much as the D-Bus `ReloadConfig` method --
            // `handle_command`'s `ReloadConfig` arm and this arm share the
            // exact same worker-thread dispatch for that reason.
            "reload" => self.spawn_config_reload(),
            // NOTE (brief deviation): the sample matched on the literal
            // `"cycle:alt_tab"` here, but `action.splitn(2, ':')` above
            // already split that string into `base = "cycle"`, `arg =
            // Some("alt_tab")` -- a match on `base` can never see the colon,
            // so as written this arm was as unreachable as the
            // `"snap:restore"` arm noted above. Matching `"cycle"` and
            // checking `arg` makes it reachable (and leaves room for other
            // `cycle:*` variants later without another silent dead arm).
            //
            // Task 11 review #1: a session's entry list is now captured
            // once by `AltTabMachine::start` and kept stable for the whole
            // session -- steps read it back via `self.alt_tab.entries()`
            // instead of recomputing `alt_tab_entries()` (and therefore a
            // possibly different length/order) on every keypress. The
            // session itself is ended by `end_alt_tab` (see its doc for the
            // chosen end condition), not here.
            "cycle" => {
                if arg.as_deref() != Some("alt_tab") {
                    return None;
                }
                if !self.alt_tab.is_active() {
                    let entries = self.window_manager.alt_tab_entries();
                    if entries.is_empty() {
                        return None;
                    }
                    // The first press goes to the window before this one, not to this one.
                    let is_on_it = entries.first().copied() == self.focused_id();
                    self.alt_tab.start(entries);
                    if is_on_it {
                        self.alt_tab.step(true);
                    }
                } else {
                    self.alt_tab.step(true);
                }
                let idx = self.alt_tab.index();
                let entries = self.alt_tab.entries().to_vec();
                if let Some(wid) = entries.get(idx).copied() {
                    // Re-review finding Important-1: an explicit
                    // toplevel-focus assertion -- see `release_layer_focus`'s
                    // own doc.
                    self.release_layer_focus();
                    let previous = self.focused_id();
                    self.window_manager.focus(wid);
                    self.sync_focus_change(previous);
                }
                self.emit(Event::AltTabState(AltTabState {
                    active: true,
                    entries,
                    index: idx,
                }));
            }
            // Security hardening: `cmd` comes from a config keybinding's
            // action string (see this fn's doc). It used to be handed to
            // `sh -c`, which gives full shell interpretation (pipes,
            // metacharacters, `$VAR` expansion) to that config-sourced
            // string, at the compositor's own privilege level. Instead it's
            // word-split into a direct argv and exec'd with no shell in
            // between -- `parse_spawn_argv` is the pure, unit-tested core
            // of that split. An empty or unparseable command is logged and
            // ignored rather than spawning anything.
            "spawn" => {
                let cmd = arg?;
                match self.spawn_argv(&cmd) {
                    Some((program, args)) => {
                        if let Err(err) = spawn_reaped(&program, &args) {
                            tracing::warn!(%err, program, "could not run what a key is bound to");
                        }
                    }
                    None => {
                        tracing::warn!("spawn action: empty or unparseable command: {cmd:?}");
                    }
                }
            }
            // Task 11 review #4: `n: u32` from an externally-parseable
            // action string (this dispatcher's own doc says it's also
            // reachable "from a D-Bus-triggered action") minus 1 is unsigned
            // subtraction -- `"workspace:0"` panicked the whole compositor
            // in debug builds (and silently wrapped to `u32::MAX` in
            // release). `checked_sub` turns that into a clean `None`
            // instead. Separately, `set_active_workspace` returns `bool`
            // ("does this workspace exist") and was being discarded, so an
            // out-of-range `"workspace:7"` against the 4-workspace default
            // used to report success (`Some(())`) having silently done
            // nothing; it's now propagated as a real failure.
            "workspace" => {
                let n: u32 = arg?.parse().ok()?;
                let idx = n.checked_sub(1)?;
                self.switch_workspace(idx)?;
            }
            "move_to_workspace" => {
                let id = self.window_manager.focused_window()?.id;
                let n: u32 = arg?.parse().ok()?;
                let idx = n.checked_sub(1)?;
                self.move_to_workspace(id, idx)?;
            }
            // NOTE (brief deviation): the sample dispatch code had a second,
            // unreachable `"snap:restore" => ...` match arm alongside this
            // one. `action.splitn(2, ':')` always assigns `base = "snap"`
            // and `arg = Some("restore")` for the action string
            // `"snap:restore"` -- matching on `base` can therefore never
            // observe `"snap:restore"` as a whole. The restore case is
            // folded into this arm's `match arg?.as_str()` instead, which is
            // the only way it's reachable.
            "snap" => {
                let id = self.window_manager.focused_window()?.id;
                match arg?.as_str() {
                    "left" => self.snap(id, SnapZone::Left)?,
                    "right" => self.snap(id, SnapZone::Right)?,
                    "up" => self.snap(id, SnapZone::Top)?,
                    "down" => self.snap(id, SnapZone::Bottom)?,
                    "restore" => self.snap_restore(id)?,
                    _ => return None,
                }
            }
            _ => return None,
        }
        self.emit_pending();
        Some(())
    }

    /// End an in-progress alt-tab session, if one is active: marks the
    /// machine inactive and emits the terminal `AltTabState { active: false,
    /// .. }` so the shell's overlay (the `contract::Event` consumer) can
    /// dismiss itself. A no-op (no event emitted) if no session is active,
    /// so callers can call this unconditionally.
    ///
    /// Task 11 review #1: nothing called `AltTabMachine::end()` anywhere in
    /// the compositor, so a session never terminated -- `is_active()` stayed
    /// `true` forever after the first `SUPER+Tab` and the shell's overlay
    /// had no way to ever be told to close. The brief/spec don't name an
    /// explicit end mechanism, so the one real WMs use was picked: alt-tab
    /// ends when the *configured `cycle:alt_tab` binding's* modifier is
    /// released -- SUPER for the default binding, but not hardcoded to it
    /// (see `watched_alt_tab_modifiers`, `alt_tab_should_end`). `SeatHandler::key`
    /// (`wlr::SeatHandler` impl below) calls this via `alt_tab_should_end`
    /// on every key event, which covers "released the modifier while still
    /// holding Tab" and "released Tab first, then the modifier" alike, and
    /// -- the fix-round correction -- recognizes the modifier's own release
    /// event by its keysym rather than relying solely on the (there, stale)
    /// modifier-held booleans; see `alt_tab_should_end`'s doc for why the
    /// booleans alone miss that event.
    pub fn end_alt_tab(&mut self) {
        if !self.alt_tab.is_active() {
            return;
        }
        self.settle_cycling();
        let entries = self.alt_tab.entries().to_vec();
        let idx = self.alt_tab.index();
        self.alt_tab.end();
        self.emit(Event::AltTabState(AltTabState {
            active: false,
            entries,
            index: idx,
        }));
        self.emit_pending();
    }

    /// The window that an alt-tab session came to is brought forward, and of all those on
    /// the way there neither the order of use nor the stacking keeps anything.
    fn settle_cycling(&mut self) {
        let entries = self.alt_tab.entries().to_vec();
        self.window_manager.end_cycling(&entries);
        if self.config.behavior.raise_on_focus {
            for id in self.stacking_order_bottom_to_top() {
                self.raise(id);
            }
        }
        // Another one may have the focus by now, by a click or as this one is gone.
        let chosen = entries.get(self.alt_tab.index()).copied();
        if let Some(id) = chosen.filter(|id| self.focused_id() == Some(*id)) {
            self.bring_forward(id);
        }
    }

    /// The modifier flags `SeatHandler::key` should watch for alt-tab's end
    /// condition: whatever the configured `cycle:alt_tab` binding names, or
    /// `SUPER` (the default binding's own modifier) if that action has no
    /// binding at all -- which cannot happen with `default_config()` but is
    /// not assumed here, since a config can in principle drop the binding
    /// entirely while alt-tab is mid-session from before the reload.
    fn watched_alt_tab_modifiers(&self) -> input::Modifiers {
        self.config
            .keybindings
            .get("cycle:alt_tab")
            .map(|combo| input::modifiers_for_tokens(&combo.modifiers))
            .unwrap_or(input::Modifiers::SUPER)
    }

    /// Whether the compositor's own keybindings are currently suppressed by a
    /// live keyboard-shortcuts inhibitor (M8).
    ///
    /// Polled straight off the runtime on every call -- never cached from
    /// `SeatHandler::shortcuts_inhibitor_toggled`. The wlr review's recorded
    /// constraint: `Runtime::set_shortcuts_inhibitor_active` announces
    /// NOTHING, so an event arm alone cannot see transitions the compositor
    /// itself drove; only lifecycle birth/destroy announce. The compositor
    /// never drives an inhibitor itself (clients do), so polling is the whole
    /// source of truth here. No runtime (every model-only unit test) reads as
    /// uninhibited.
    ///
    /// An inhibitor counts while what had the keyboard when it came has it, and not while a
    /// popup of something else does. `wlr` keeps it active wherever the focus goes, and does not
    /// say what it is of.
    fn shortcuts_inhibited(&self) -> bool {
        let holder = self.keyboard_root();
        holder.is_some()
            && self.inhibitors.values().any(|of| *of == holder)
            && self
                .wayland
                .runtime()
                .is_some_and(|rt| rt.shortcuts_inhibited())
    }

    /// Tell of it if the shortcuts are held back now, or not any more. That can come of all
    /// that moves the keyboard, and so this is to be called after each turn of the loop.
    ///
    /// Not while the settings app records one: the bar would have its badge for a moment. But
    /// any program can say that it is that one, so that is only for a while.
    fn tell_of_inhibitors(&mut self) {
        let now = std::time::Instant::now();
        let is_recording = self.is_recording_a_shortcut();
        self.recording = match self.recording.take() {
            Some(it) if it.is_on == is_recording => Some(it),
            // It has what it was for. The next one is another.
            Some(it) if it.is_on && it.has_shortcut => None,
            Some(it) if it.is_on => Some(Recording {
                before: it.before + (now - it.since),
                since: now,
                is_on: false,
                ..it
            }),
            Some(it) if now < it.since + RECORDING_PAUSES => Some(Recording {
                since: now,
                is_on: true,
                ..it
            }),
            _ => is_recording.then_some(Recording {
                before: std::time::Duration::ZERO,
                since: now,
                is_on: true,
                has_shortcut: false,
            }),
        };
        let recording = self.recording.as_ref().filter(|it| it.is_on);
        let until = recording.map(|it| it.since + RECORDING_TAKES.saturating_sub(it.before));
        let until = until.filter(|until| now < *until);
        if let Some(until) = until
            && self.recording_wake.is_none_or(|at| at <= now)
        {
            self.recording_wake = Some(until);
            self.wake_in(until - now);
        }
        let inhibited = self.shortcuts_inhibited() && until.is_none();
        if inhibited != self.told_inhibited {
            self.told_inhibited = inhibited;
            self.emit(Event::ShortcutsInhibited(inhibited));
            self.emit_pending();
        }
    }

    /// Whether a modifier key may do something by itself now: not in the middle of something
    /// else, for which it may be meant.
    fn may_tap(&self) -> bool {
        !self.session_locked
            && self.held_buttons.is_empty()
            && !self.touch_active
            && !self.alt_tab.is_active()
            && self.drag.window_id().or(self.resize.window_id()).is_none()
            && !self.shortcuts_inhibited()
    }

    /// Whether the settings app has the keyboard and holds back the shortcuts: it records one.
    fn is_recording_a_shortcut(&self) -> bool {
        let Some(PopupRoot::Window(id)) = self.keyboard_root() else {
            return false;
        };
        let window = self.window_manager.get(id);
        window.is_some_and(|window| window.app_id == icedtea_contract::SETTINGS_APP_ID)
            && self.shortcuts_inhibited()
    }

    /// Whether the shortcut that ends the session, which was just pressed, is for the client.
    ///
    /// No inhibitor has it, or a program could keep the user from it, but for the settings app,
    /// which has to be able to record it. Any program can say that it is that one, so whoever
    /// presses it twice, with no other key, click or touch between, gets out.
    fn keeps_quit(&mut self) -> bool {
        let is_first = !std::mem::replace(&mut self.quit_was_kept, false);
        self.quit_was_kept = is_first && self.is_recording_a_shortcut();
        self.quit_was_kept
    }

    /// Human-readable name of the live keyboard's layout (M8), or `None`
    /// when no keyboard is tracked or its keymap cannot be read.
    ///
    /// The runtime only exposes the full keymap string
    /// (`KeyboardState::keymap`), which is kilobytes of xkb source -- not an
    /// indicator. The name is resolved through this crate's own `xkbcommon`
    /// copy (already a dependency for the keybinding matcher): compile the
    /// keymap, read layout 0's name (`"us"` compiles to `"English (US)"`).
    /// An uncompilable keymap (a hostile client uploaded garbage the seat
    /// accepted) or an empty layout set reads as `None`, never a panic, and
    /// an empty layout name (an unnamed layout) reads as `None` rather than
    /// an empty badge. No runtime reads as `None`, matching the default.
    fn keyboard_layout_name(&self) -> Option<String> {
        let keymap = self
            .wayland
            .runtime()
            .and_then(|rt| rt.keyboard_state())
            .and_then(|state| state.keymap)?;
        let context = xkbcommon::xkb::Context::new(xkbcommon::xkb::CONTEXT_NO_FLAGS);
        let map = xkbcommon::xkb::Keymap::new_from_string(
            &context,
            keymap,
            xkbcommon::xkb::KEYMAP_FORMAT_TEXT_V1,
            xkbcommon::xkb::KEYMAP_COMPILE_NO_FLAGS,
        )?;
        if map.num_layouts() == 0 {
            return None;
        }
        let name = map.layout_get_name(0);
        (!name.is_empty()).then(|| name.to_string())
    }

    /// Snap `id` to `zone` on the (first) output. It is no longer maximized
    /// then. A no-op returning `None` when
    /// `behavior.snap_enabled` is off (review finding I3: the flag had no
    /// consumers, so a user who disabled snapping still got snapping from
    /// both the `snap:*` actions and the drag machine).
    pub fn snap(&mut self, id: WindowId, zone: SnapZone) -> Option<()> {
        if !self.config.behavior.snap_enabled {
            return None;
        }
        let output_geo = self.usable_geo_for_pointer()?;
        let gap = self.config.appearance.snap_gap;
        self.let_go_of(id);
        self.unfloat(id, Some(zone));
        if self.window_manager.get(id)?.maximized {
            self.window_manager.set_maximized(id, false);
        }
        self.place(id, layout::snapped_geometry(output_geo, zone, gap));
        self.sync_window_to_scene(id);
        Some(())
    }

    /// Have `id` float where it last did, if it is snapped or maximized.
    /// Deliberately *not* gated on `snap_enabled`: a window
    /// snapped before the flag was turned off must still be restorable.
    pub fn snap_restore(&mut self, id: WindowId) -> Option<()> {
        self.let_go_of(id);
        self.float(id);
        self.sync_window_to_scene(id);
        Some(())
    }

    /// Apply a new `Config` to a *live* session: swap in the new
    /// keybindings/appearance/behavior and reconcile the workspace list,
    /// **without closing any client**. Returns the events the caller should
    /// queue (via `apply_reloaded_config`).
    ///
    /// Window rows survive the reload untouched -- their `WindowId`, focus,
    /// focus MRU, workspace assignment, geometry, client bindings, and
    /// mapped/minimized/maximized/fullscreen state all persist, as do the
    /// saved restore-geometry maps and title rasters that key off those ids.
    /// The manager is never rebuilt, so `next_id`/`seq` advance monotonically
    /// on their own and no id is ever reissued. This is the whole point of
    /// the M3 rewrite: a `SUPER+SHIFT+r` / D-Bus `ReloadConfig` no longer
    /// abandons every client to a permanently-invisible, unmodelled limbo.
    ///
    /// Anybody may cause a reload at any time, by a change of any setting, so
    /// only what differs from the config in use is applied. What the user is in
    /// the middle of goes on, unless it goes by a setting that changed: a drag
    /// with its snap preview and a resize by those of snapping, and an alt-tab
    /// session by the keybindings and the workspaces. A drag is taken back
    /// then, and a resize leaves the size that it has reached. The end of an
    /// alt-tab session is a state change with no natural event, so the terminal
    /// `AltTabState{active: false, ..}` is appended to `events` (rather than via
    /// `end_alt_tab()`, which would flush on its own) so a shell overlay
    /// rendered from the last `active: true` gets its dismiss signal in order
    /// with the reload's other events.
    ///
    /// The workspace list is reconciled in place by
    /// [`WindowManager::set_workspace_names`]: names are renamed/extended/
    /// truncated, and a window on a now-removed workspace index migrates to
    /// workspace 0. One `WorkspaceList` is emitted if they changed, and one
    /// `ConfigReloaded` always: whoever asked for the reload waits for it.
    pub fn apply_config(&mut self, cfg: Config) -> Vec<Event> {
        let mut events: Vec<Event> = Vec::new();

        let snapping = |cfg: &Config| (cfg.behavior.snap_enabled, cfg.appearance.snap_gap);
        if snapping(&cfg) != snapping(&self.config) {
            self.end_resize();
            self.cancel_grab();
        }
        let has_other_keys = cfg.keybindings != self.config.keybindings;
        let has_other_workspaces = cfg.workspace_names != self.config.workspace_names;
        if self.alt_tab.is_active() && (has_other_keys || has_other_workspaces) {
            events.push(Event::AltTabState(AltTabState {
                active: false,
                entries: self.alt_tab.entries().to_vec(),
                index: self.alt_tab.index(),
            }));
            self.settle_cycling();
            self.alt_tab = input::AltTabMachine::new();
        }

        // Review finding I4: revalidate keybindings against the new config.
        if has_other_keys {
            input::warn_about_keybindings(&cfg.keybindings);
        }
        if has_other_workspaces {
            // Reconcile the workspace list in place -- no window row is dropped;
            // a window on a removed workspace index migrates to workspace 0.
            self.window_manager
                .set_workspace_names(cfg.workspace_names.clone());

            // Mirrors review finding I6 (`forget_window`'s same guard): a
            // truncated/clamped active workspace can leave migrated windows
            // sitting visible with no `focused_window`, since
            // `set_workspace_names` clears each migrated window's own
            // `focused` flag but never re-picks a successor. Belt-and-braces --
            // a no-op when focus is already valid -- picking the MRU candidate
            // here (rather than a manual seat call) lets the existing
            // `apply_reloaded_config`/`sync_scene` path carry it to the seat.
            if self.window_manager.focused_window().is_none() {
                let active = self.window_manager.active_workspace();
                self.window_manager.refocus_after_hide(active);
            }
            events.push(Event::WorkspaceList(self.window_manager.workspace_info()));
        }
        events.push(Event::ConfigReloaded(cfg.appearance.clone().into()));
        // A new palette is a theme change, and the icon theme may have
        // changed with it. Other reloads keep every raster.
        if self.config.appearance.palette != cfg.appearance.palette {
            self.title_icons.refresh();
            self.button_glyph_cache.clear();
        }
        self.config = cfg;
        events
    }

    /// Resolve `mods`+`keysym` against the configured keybindings and apply
    /// the matched action, if any.
    pub fn handle_key(&mut self, mods: input::Modifiers, keysym: u32) -> Option<()> {
        let action = input::match_action(&self.config.keybindings, mods, keysym)?;
        self.apply_action(&action)
    }

    /// [`Self::handle_key`], for the actions that a locked session allows.
    /// Returns whether there was one.
    fn handle_key_while_locked(&mut self, mods: input::Modifiers, keysym: u32) -> bool {
        let action = input::match_action(&self.config.keybindings, mods, keysym);
        action
            .filter(|action| is_safe_while_locked(action))
            .is_some_and(|action| self.apply_action(&action).is_some())
    }

    /// Dispatch a pointer event (output logical coordinates) through the
    /// drag/snap state machine. See `PointerEvent` for the three cases.
    pub fn handle_pointer(&mut self, event: PointerEvent) -> Option<()> {
        match event {
            PointerEvent::Press { id, pointer } => self.handle_pointer_press(id, pointer),
            PointerEvent::Motion { pointer } => self.handle_pointer_motion(pointer),
            PointerEvent::Release { pointer } => self.handle_pointer_release(pointer),
        }
    }

    /// Click-to-focus window `id`. `None` if there is no such window.
    fn focus_pressed_window(&mut self, id: WindowId) -> Option<()> {
        let previous = self.focused_id();
        self.window_manager.focus(id)?;
        // Re-review finding Important-1: click-to-focus is an explicit
        // toplevel-focus assertion -- see `release_layer_focus`'s own doc.
        // Round-2 finding Important-2: after the `?`, not before -- an
        // early return here (an unknown `id`) must leave `layer_focus`
        // untouched, not clear it for a focus assertion that never
        // actually happened.
        self.release_layer_focus();
        // Focus changes the client's activation state, so it has to reach
        // the client too (C1) -- both ends of the transition, not just the
        // new one (New-1).
        self.sync_focus_change(previous);
        // Task 11 re-review round 3 #2: flush right after `focus()`
        // mutates, before any of the `?`-early-returns below (e.g.
        // `decoration_action_for` returning `None` for a fullscreen
        // window) can skip the trailing `emit_pending()` call at the end
        // of this function and leave the focus event sitting queued until
        // some unrelated later flush.
        self.emit_pending();
        Some(())
    }

    /// Whether a press at `(x, y)` goes to a popup, a layer surface or an X11
    /// menu and not to the window [`Self::window_at_point`] finds there, and if
    /// so, the window that it belongs to, if that is known.
    fn press_above_windows(&self, x: f64, y: f64) -> Option<Option<WindowId>> {
        let rt = self.wayland.runtime()?;
        if let Some(popup) = rt.popup_at(x, y) {
            let entry = self.popups.get(&crate::wayland::PopupKey::new(popup));
            return Some(entry.and_then(|entry| match entry.root {
                PopupRoot::Window(id) => Some(id),
                PopupRoot::Layer(_) => None,
            }));
        }
        let menu = rt.xwayland_surface_at(x, y);
        // One below them shows where a window's client leaves a part of it free.
        let layer = rt.layer_surface_at(x, y);
        let layer = layer.and_then(|id| self.layers.get(&id));
        let above = layer.is_some_and(|entry| layer_is_above_windows(entry.layer))
            || menu.is_some_and(|sid| self.override_redirect.contains_key(&sid));
        above.then_some(None)
    }

    /// Whether a press at `(x, y)` is on none of the surfaces that the shell and its like have
    /// above the windows. See [`Event::PressedOutside`].
    fn is_outside_layers(&self, x: f64, y: f64) -> bool {
        let Some(rt) = self.wayland.runtime().filter(|_| !self.session_locked) else {
            return false;
        };
        if let Some(popup) = rt.popup_at(x, y) {
            let entry = self.popups.get(&crate::wayland::PopupKey::new(popup));
            return !entry.is_some_and(|entry| matches!(entry.root, PopupRoot::Layer(_)));
        }
        let layer = rt.layer_surface_at(x, y);
        let layer = layer.and_then(|id| self.layers.get(&id));
        // The words that an input method offers are for what is typed, also in a menu.
        let is_on_words = self.input_popup_nodes.iter().any(|(popup, node)| {
            let (Some(at), Some(size)) = (rt.node_position(*node), rt.input_popup_size(*popup))
            else {
                return false;
            };
            let is_in = |at: i32, long: i32, to: f64| {
                (0.0..f64::from(long)).contains(&(to - f64::from(at)))
            };
            is_in(at.0, size.0, x) && is_in(at.1, size.1, y)
        });
        !is_on_words && !layer.is_some_and(|entry| layer_is_above_windows(entry.layer))
    }

    /// Pointer button press at `pointer` (output logical coordinates) on
    /// window `id`: focuses the window (click-to-focus), then, if the press
    /// hits the title bar's move area, begins a drag; otherwise applies
    /// whatever discrete decoration action (close/maximize/minimize) was
    /// hit.
    ///
    /// Task 11 re-review #2: this used to skip straight to
    /// `decoration_action_for`, which gates on `w.focused` -- so pressing
    /// an unfocused window's title bar or buttons did nothing at all (no
    /// focus change, no drag, no click action) since the gate always failed
    /// on the first click. Focusing first (unconditionally; `focus` on an
    /// already-focused window is a no-op) makes the very click that should
    /// raise a window also be the click that acts on it, matching ordinary
    /// click-to-focus window manager behavior.
    fn handle_pointer_press(&mut self, id: WindowId, pointer: (i32, i32)) -> Option<()> {
        // Round-2 re-review, same security class as finding F1: while the
        // session is locked, a pointer press must not touch the model at
        // all. Everything below this line acts on a window the lock screen
        // is covering -- it moves model focus (which decides who holds the
        // keyboard the instant the session unlocks), clears that window's
        // attention hint via `WindowManager::focus`, and can fire a
        // decoration action, so a blind click behind the lock screen could
        // close a window outright.
        //
        // Nothing the lock surface needs is gated here. Its input never
        // reaches this method: wlroots routes pointer events to the lock
        // surface through the seat itself, and this handler only ever
        // consults `window_at_point`, which answers from the *model* --
        // where a lock surface is not a row at all. The compositor's own
        // seat reconciliation is already lock-gated the same way
        // (`sync_seat_focus`/`sync_window_to_scene`), so this closes the one
        // remaining path into the model that a locked session left open.
        if self.session_locked {
            tracing::debug!(
                ?id,
                "ignoring a pointer press on a model window while the session is locked"
            );
            return None;
        }
        self.focus_pressed_window(id)?;
        let geo = self.window_manager.get(id)?.geometry;
        // Despite its parameter name, `decoration_action_for`/`hit_test`
        // compares against `title_bar_rect`/`button_rects`, which are
        // themselves in the window's absolute (output) geometry space (see
        // the existing `decoration_action_for_returns_close_on_button_click`
        // test, which passes `geo.x + geo.width - 5` -- an absolute
        // coordinate -- as its "local" point). So `pointer` is passed
        // through unconverted here; only the drag `grab_offset` below is a
        // genuine window-relative offset.
        let action = self.decoration_action_for(id, pointer)?;
        if action != crate::decoration::DecorationAction::None {
            self.bring_forward(id);
        }
        if action == crate::decoration::DecorationAction::Move {
            self.begin_drag(id, geo, pointer);
        } else {
            // A button action: give it its pressed color for the span of
            // applying it. Not a model mutation -- `ssd_press` is scene-only
            // state, so this costs one extra `sync_window_to_scene` call and
            // no additional `contract::Event`.
            if let Some(idx) = crate::decoration::button_at(geo, pointer) {
                self.ssd_press = Some((id, idx));
                self.sync_window_to_scene(id);
            }
            self.apply_decoration_action(id, action);
            // The action already ran (close/maximize/minimize); nothing is
            // still "held down." Clearing before this function's own
            // `sync_window_to_scene` (below `apply_decoration_action`'s own,
            // via e.g. `toggle_maximized`) keeps a window that outlives the
            // click (maximize) from being left with a stuck pressed tint.
            self.ssd_press = None;
            self.sync_window_to_scene(id);
        }
        self.emit_pending();
        Some(())
    }

    fn begin_drag(&mut self, id: WindowId, frame: Rectangle, pointer: (i32, i32)) {
        let grab_offset = (pointer.0 - frame.x, pointer.1 - frame.y);
        self.drag.begin(id, grab_offset);
        self.held = self.held_as_it_is(id);
        self.loosened = None;
    }

    /// Have the window that is dragged float, if it is maximized or snapped: it gets the size
    /// back that it had before, with the pointer at the same part of its title bar. Not for a
    /// click, though: returns whether the window goes along with `pointer`.
    fn loosen(&mut self, id: WindowId, pointer: (i32, i32)) -> bool {
        let Some(was) = self.held_as_it_is(id) else {
            return false;
        };
        if !(was.is_maximized || was.is_snapped) {
            return true;
        }
        let (frame, (x, y)) = (was.geometry, self.drag.grab_offset());
        let (right, down) = (pointer.0 - frame.x - x, pointer.1 - frame.y - y);
        if right.abs().max(down.abs()) < LOOSEN_AFTER {
            return false;
        }
        let loosened = Loosened {
            was,
            floating: self.floating.remove(&id),
        };
        let Rectangle { width, height, .. } = loosened.floating.map_or(frame, |to| to.geometry);
        let grab_offset = (x * width / frame.width.max(1), y.min(height - 1));
        self.drag.begin(id, grab_offset);
        let (x, y) = self.drag.move_to(pointer);
        if was.is_maximized {
            self.window_manager.set_maximized(id, false);
        }
        let geometry = Rectangle {
            x,
            y,
            width,
            height,
        };
        self.window_manager.set_geometry(id, geometry);
        self.held = self.held_as_it_is(id);
        self.loosened = Some(loosened);
        self.sync_window_to_scene(id);
        true
    }

    /// What must stay as it is of window `id` for as long as the pointer holds it.
    fn held_as_it_is(&self, id: WindowId) -> Option<Held> {
        let w = self.window_manager.get(id)?;
        Some(Held {
            id,
            geometry: w.geometry,
            workspace: w.workspace,
            is_visible: self.window_manager.is_visible(w),
            is_fullscreen: w.fullscreen,
            is_maximized: w.maximized,
            is_snapped: self.floating.get(&id).is_some_and(|f| f.snapped.is_some()),
        })
    }

    /// A drag or a resize is over once something else decides where its window is, or whether
    /// it is there at all: a key, its client, a command. What that says of it counts, and all
    /// else of it is as before the grab.
    ///
    /// Whatever changes a window has it synced, and so this is asked there, but for one that
    /// is gone.
    fn end_stale_grab(&mut self) {
        let grabbed = self.drag.window_id().or(self.resize.window_id());
        let Some(held) = self.held.filter(|held| grabbed == Some(held.id)) else {
            return;
        };
        let is = self.held_as_it_is(held.id);
        if is == Some(held) {
            return;
        }
        let place = |held: Held| {
            let is_free = !(held.is_fullscreen || held.is_maximized || held.is_snapped);
            (held.geometry, is_free)
        };
        if is.map(place) == Some(place(held)) {
            // It is only out of sight.
            self.cancel_grab();
        } else {
            self.end_grab();
        }
    }

    /// Have a resize be done with the size that it has reached. `None` if there is none.
    fn end_resize(&mut self) -> Option<()> {
        let (id, before) = self.resize.start()?;
        let edges = self.resize.edges();
        self.resize.end();
        let geometry = self.window_manager.get(id)?.geometry;
        if geometry != before {
            // Its size is the user's choice now, snapped or not.
            self.floating.remove(&id);
            self.resized.insert(id, (edges, geometry));
        }
        self.sync_window_to_scene(id);
        self.emit_pending();
        Some(())
    }

    /// End a drag or a resize of window `id`, as something else is about to place it.
    fn let_go_of(&mut self, id: WindowId) {
        if self.drag.window_id().or(self.resize.window_id()) == Some(id) {
            self.cancel_grab();
        }
    }

    fn end_grab(&mut self) {
        self.drag.cancel();
        self.resize.end();
        self.snap_preview = None;
        self.sync_snap_preview();
    }

    /// Have the window that is dragged or resized as it was before. Returns whether there is one.
    fn cancel_grab(&mut self) -> bool {
        let resized = self.resize.start();
        let Some(id) = self.drag.window_id().or(resized.map(|(id, _)| id)) else {
            return false;
        };
        self.end_grab();
        let mut before = resized.map(|(_, geometry)| geometry);
        if let Some(loosened) = self.loosened.take().filter(|_| resized.is_none()) {
            before = Some(loosened.was.geometry);
            self.window_manager
                .set_maximized(id, loosened.was.is_maximized);
            let floating = loosened.floating.map(|floating| (id, floating));
            self.floating.extend(floating);
        }
        if let Some(geometry) = before {
            self.window_manager.set_geometry(id, geometry);
        }
        self.sync_window_to_scene(id);
        self.emit_pending();
        true
    }

    /// The frame of `w` as it is on the screen.
    fn shown_geometry(&self, w: &crate::window::Window) -> Rectangle {
        let (x, y) = self
            .drag
            .position_of(w.id)
            .unwrap_or((w.geometry.x, w.geometry.y));
        Rectangle { x, y, ..w.geometry }
    }

    /// Have the pointer take the window along that it drags. Only the scene is told, not the
    /// client: an X11 one learns its place when it is let go of.
    fn move_dragged(&mut self, id: WindowId, pointer: (i32, i32)) {
        self.drag.move_to(pointer);
        let Some(w) = self.window_manager.get(id) else {
            return;
        };
        let ssd =
            crate::decoration::has_ssd(&w.app_id, w.client_decorations_requested, w.fullscreen);
        let content = crate::decoration::content_rect(self.shown_geometry(w), ssd);
        self.sync_decoration(id);
        self.wayland.set_position(id, content.x, content.y);
    }

    /// Recompute which title-bar button, if any, `pointer` (output logical
    /// coordinates) sits over, and re-sync whichever window(s) that changes
    /// -- the one that lost the hover, the one that gained it, or both.
    ///
    /// Scene-only state (`ssd_hover`'s own doc): no `contract::Event` is
    /// ever queued from here, only a `sync_window_to_scene` push to the
    /// seam.
    fn update_ssd_hover(&mut self, pointer: (i32, i32), over: Option<WindowId>) {
        let hovered = over.and_then(|id| {
            let geo = self.window_manager.get(id)?.geometry;
            crate::decoration::button_at(geo, pointer).map(|idx| (id, idx))
        });
        if hovered == self.ssd_hover {
            return;
        }
        let old_id = self.ssd_hover.map(|(id, _)| id);
        let new_id = hovered.map(|(id, _)| id);
        self.ssd_hover = hovered;
        if let Some(id) = old_id {
            self.sync_window_to_scene(id);
        }
        if let Some(id) = new_id.filter(|id| Some(*id) != old_id) {
            self.sync_window_to_scene(id);
        }
    }

    /// Honors a client move request (`xdg_toplevel.move`): only when the
    /// pointer is pressed and currently over `id`'s window; begins the
    /// existing `DragMachine` grab. A no-op otherwise -- per
    /// `wlr::ToplevelHandler::request_move`'s doc, an interactive move that
    /// never starts is legal, not a protocol violation, so there is nothing
    /// to answer.
    ///
    /// Finding 6, testing: the success path (guards pass, `self.drag.begin`
    /// actually runs) is untested -- it needs a live `wlr::Runtime` to read
    /// a real `pointer_position()` from, and there is no headless-runtime
    /// way to inject one in this crate's unit tests, the same gap
    /// `arrange_layers_leaves_layer_focus_alone_and_unmap_clears_it`
    /// documents for a live keyboard device.
    fn begin_client_move(&mut self, id: WindowId) {
        if !self.client_grab_requests_allowed() {
            tracing::debug!(
                ?id,
                "refusing a client move request while the session is locked"
            );
            return;
        }
        if !self.pointer_pressed {
            return;
        }
        let Some(rt) = self.wayland.runtime() else {
            return;
        };
        let (px, py) = rt.pointer_position();
        let pointer = (px as i32, py as i32);
        if self.window_at_point(pointer) != Some(id) {
            return;
        }
        let w = self.window_manager.get(id).filter(|w| !w.fullscreen);
        let Some(geo) = w.map(|w| w.geometry) else {
            return;
        };
        // Baseline behavior: an interactive move raises and focuses, the
        // same as `handle_pointer_press`'s click-to-focus-then-drag path.
        let previous = self.focused_id();
        if self.window_manager.focus(id).is_none() {
            return;
        }
        self.sync_focus_change(previous);
        self.bring_forward(id);
        self.begin_drag(id, geo, pointer);
        self.emit_pending();
    }

    /// Reframe `window_id` around `drawn`, the window geometry its client
    /// committed, when that differs from the frame's content size -- see
    /// `ToplevelHandler::surface_committed` for why and when. The frame
    /// keeps its top-left corner, unless this is the answer to a resize by
    /// the top or the left: then the edge across from that one stays where
    /// it is. A no-op mid-resize (the pointer drives the size), maximized
    /// (xdg-shell obliges the client to fill the size it is given, and a
    /// window a rule maximizes at map must not be shrunk to the placeholder
    /// it first drew), fullscreen (the client is centred and letterboxed
    /// rather than reframed), or for an empty geometry (nothing drawn yet).
    fn adopt_drawn_size(&mut self, window_id: WindowId, drawn: wlr::Box2D) {
        if self.resize.window_id() == Some(window_id) {
            return;
        }
        let resized = self.resized.remove(&window_id);
        let Some(w) = self.window_manager.get(window_id) else {
            return;
        };
        if w.fullscreen || w.maximized || drawn.width <= 0 || drawn.height <= 0 {
            return;
        }

        let ssd = crate::decoration::has_ssd(&w.app_id, w.client_decorations_requested, false);
        let content = crate::decoration::content_rect(w.geometry, ssd);
        if (drawn.width, drawn.height) == (content.width, content.height) {
            return;
        }
        let mut frame = crate::decoration::frame_rect(
            icedtea_contract::Rectangle {
                width: drawn.width,
                height: drawn.height,
                ..content
            },
            ssd,
        );
        let was = w.geometry;
        // Not once something else has placed it.
        let resized = resized.filter(|(_, frame)| *frame == was);
        if let Some((edges, _)) = resized {
            if edges.left {
                frame.x = was.x + was.width - frame.width;
            }
            if edges.top {
                // The title bar stays on the screen, though.
                let output = self.output_for_window(was);
                let output = output.and_then(|it| self.outputs.get(&it));
                let highest = output.map_or(was.y, |it| it.usable.y.min(was.y));
                frame.y = (was.y + was.height - frame.height).max(highest);
            }
        }
        tracing::debug!(
            ?window_id,
            configured = ?(content.width, content.height),
            drawn = ?(drawn.width, drawn.height),
            "the client drew a different size than configured; reframing"
        );
        self.window_manager.set_geometry(window_id, frame);
        if self.drag.window_id() == Some(window_id) {
            self.held = self.held_as_it_is(window_id);
        }
        self.sync_window_to_scene(window_id);
        self.emit_pending();
    }

    /// Have a window that opens larger than was made room for be all on its output, which has
    /// this much room, and no larger than that.
    fn fit_on_output(&mut self, id: WindowId, usable: Option<Rectangle>) {
        let (Some(w), Some(usable)) = (self.window_manager.get(id), usable) else {
            return;
        };
        if w.maximized || w.fullscreen {
            return;
        }
        let frame = w.geometry;
        let (width, height) = (
            frame.width.min(usable.width),
            frame.height.min(usable.height),
        );
        let (x, y) = Self::clamp_top_left(frame.x, frame.y, width, height, usable);
        let fitting = Rectangle {
            x,
            y,
            width,
            height,
        };
        if fitting != frame {
            self.window_manager.set_geometry(id, fitting);
            self.sync_window_to_scene(id);
            self.emit_pending();
        }
    }

    /// Same guards as [`Self::begin_client_move`], for `xdg_toplevel.resize`:
    /// maps the client's `wlr::Edges` onto `input::ResizeEdges`
    /// ([`resize_edges_from_wlr`]) and begins the existing `ResizeMachine`
    /// grab.
    ///
    /// Finding 6, testing: same untested-success-path limitation as
    /// `begin_client_move` -- see its doc. `resize_edges_from_wlr` is
    /// exactly the part of this method that stays testable without a live
    /// pointer.
    fn begin_client_resize(&mut self, id: WindowId, edges: wlr::Edges) {
        if !self.client_grab_requests_allowed() {
            tracing::debug!(
                ?id,
                "refusing a client resize request while the session is locked"
            );
            return;
        }
        if !self.pointer_pressed {
            return;
        }
        let Some(rt) = self.wayland.runtime() else {
            return;
        };
        let (px, py) = rt.pointer_position();
        let pointer = (px as i32, py as i32);
        if self.window_at_point(pointer) != Some(id) {
            return;
        }
        let w = self.window_manager.get(id);
        if w.is_some_and(|w| !w.fullscreen && !w.maximized) {
            self.begin_resize(id, resize_edges_from_wlr(edges), pointer);
        }
    }

    /// Pointer motion at `pointer` (output logical coordinates) during an
    /// in-progress drag: takes the window along, and updates the snap-zone preview
    /// (rendering consumes `self.snap_preview`).
    fn handle_pointer_motion(&mut self, pointer: (i32, i32)) -> Option<()> {
        let over = self.window_at_point(pointer);
        self.handle_pointer_motion_with_hit(pointer, over)
    }

    /// [`Self::handle_pointer_motion`] with the "which window is under the
    /// pointer" hit test already computed.
    ///
    /// Finding F12: the real `SeatHandler::pointer_motion` needs that answer
    /// for its own cursor-shape tracking anyway, and `window_at_point` walks
    /// the windows -- so it is
    /// computed once there and threaded through here rather than recomputed
    /// inside `update_ssd_hover`. `handle_pointer_motion` stays as the
    /// compute-it-yourself entry point for `handle_pointer`'s public
    /// `PointerEvent` dispatch, which unit tests drive directly.
    fn handle_pointer_motion_with_hit(
        &mut self,
        pointer: (i32, i32),
        over: Option<WindowId>,
    ) -> Option<()> {
        // Hover feedback tracks the pointer independently of drag/resize --
        // it must run even on every one of the early returns below, since
        // e.g. `self.drag.window_id()?` failing (no drag in progress, the
        // ordinary case whenever the pointer merely moves over a title bar)
        // must not skip it.
        // The model does not know where a window is that is dragged, and there is nothing to
        // press meanwhile.
        let is_dragged = self.drag.window_id().is_some();
        self.update_ssd_hover(pointer, over.filter(|_| !is_dragged));
        // An interactive resize (started by the client's `resize_request`)
        // takes precedence: it owns the pointer until the button is
        // released.
        if let Some(id) = self.resize.window_id() {
            let geometry = self.resize.geometry_for(pointer)?;
            self.window_manager.set_geometry(id, geometry)?;
            self.held = self.held_as_it_is(id);
            self.sync_window_to_scene(id);
            self.emit_pending();
            return Some(());
        }
        let id = self.drag.window_id()?;
        if !self.loosen(id, pointer) {
            return Some(());
        }
        self.move_dragged(id, pointer);
        let output_geo = self.usable_geo_for_pointer()?;
        let threshold = self.config.appearance.snap_gap.max(1) * 4;
        // Review finding I3: with snapping disabled the drag machine is
        // never told about zones at all, so no preview is staged *and*
        // `handle_pointer_release` can only ever produce a plain move.
        if !self.config.behavior.snap_enabled {
            self.snap_preview = None;
            self.sync_snap_preview();
            return Some(());
        }
        self.drag.motion(pointer, output_geo, threshold);
        self.snap_preview = self.drag.preview_zone().map(|zone| {
            layout::snapped_geometry(output_geo, zone, self.config.appearance.snap_gap)
        });
        self.sync_snap_preview();
        Some(())
    }

    /// Pointer button release at `pointer` (output logical coordinates):
    /// ends the drag, either snapping the window to the previewed zone or
    /// moving it to `pointer - grab_offset`.
    fn handle_pointer_release(&mut self, pointer: (i32, i32)) -> Option<()> {
        if let Some(id) = self.resize.window_id() {
            let geometry = self.resize.geometry_for(pointer)?;
            self.window_manager.set_geometry(id, geometry);
            return self.end_resize();
        }
        let id = self.drag.window_id()?;
        if !self.loosen(id, pointer) {
            self.end_grab();
            return Some(());
        }
        let (x, y) = self.drag.move_to(pointer);
        self.snap_preview = None;
        self.sync_snap_preview();
        match self.drag.end() {
            input::DragResult::Snapped(zone) => {
                // It did not float in between.
                let floating = self.loosened.take().and_then(|loosened| loosened.floating);
                self.floating.extend(floating.map(|to| (id, to)));
                self.snap(id, zone)?;
            }
            input::DragResult::Moved => {
                let geo = self.window_manager.get(id)?.geometry;
                self.window_manager
                    .set_geometry(id, Rectangle { x, y, ..geo })?;
                self.sync_window_to_scene(id);
            }
            input::DragResult::Restored => {}
        }
        self.emit_pending();
        Some(())
    }

    /// A client mapped a new toplevel. Creates the model window at a cascade
    /// position, binds it to `toplevel`, and reconciles focus.
    pub fn new_toplevel(
        &mut self,
        toplevel: crate::wayland::ToplevelKey,
        app_id: &str,
        title: &str,
        pid: u32,
    ) {
        // Default toplevel size: real geometry arrives from the client's
        // first commit, which isn't known yet; `PLACEHOLDER_SIZE` is the
        // model's placeholder until then. Position cascades off whatever is
        // already mapped so new windows don't stack exactly on top of each
        // other.
        let occupied: Vec<icedtea_contract::Rectangle> = self
            .window_manager
            .windows_in_workspace(self.window_manager.active_workspace())
            .iter()
            .map(|w| w.geometry)
            .collect();
        let output_geo = self
            .usable_geo_for_pointer()
            .unwrap_or(icedtea_contract::Rectangle {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            });
        // Review finding M7: cascade positions wrap inside the output (and
        // count only this workspace's windows) so the Nth window can't open
        // off-screen with no title bar to grab.
        let (x, y) = layout::cascade_point_in(&occupied, PLACEHOLDER_SIZE, 24, output_geo);
        let geometry = icedtea_contract::Rectangle {
            x,
            y,
            width: PLACEHOLDER_SIZE.0,
            height: PLACEHOLDER_SIZE.1,
        };
        // `add_window` autofocuses, so this is a focus change like any other
        // (New-1): capture the outgoing focus before it happens.
        let previous = self.focused_id();
        let id = self.window_manager.add_window(app_id, title, pid, geometry);
        self.wayland.bind(id, toplevel);
        // It has its place since it was created, below those that were since.
        self.raise(id);
        self.keep_back_behind_lock(id, previous);
        // Any decoration preference this client stated before it had a model
        // row (the normal ordering -- see `pending_decorations`) lands now.
        // The client itself was already answered at `initial_commit`, with
        // this same preference and the app-id both in hand (L1), so there is
        // nothing to re-negotiate here -- only the model to bring in line
        // with what the client was told.
        let requested = self.pending_decorations.remove(&toplevel).flatten();
        if requested.is_some() {
            self.window_manager
                .set_client_decorations_requested(id, requested);
        }
        // Explicit sync of the new window first (re-review minor 2):
        // `sync_focus_change` also reaches it today, but only because
        // `add_window` autofocuses onto the active workspace.
        self.sync_window_to_scene(id);
        self.sync_focus_change(previous);
        self.emit_pending();
    }

    /// Window `id`, which has just opened on top, takes neither the keyboard nor the place on
    /// top from those that had them while the session is locked: what the user types after the
    /// unlock goes where they were. It goes right below the one on top, and all others stay.
    fn keep_back_behind_lock(&mut self, id: WindowId, previous: Option<WindowId>) {
        if !self.session_locked {
            return;
        }
        if let Some(previous) = previous {
            self.window_manager.focus(previous);
        }
        for above in self.window_manager.from_the_top_one(id) {
            self.raise(above);
        }
    }

    /// The decoration preference of a toplevel that is not mapped: parked if
    /// it never was, its window's if it was.
    fn opening_decorations(&self, key: crate::wayland::ToplevelKey) -> Option<bool> {
        match self.wayland.window_for(key) {
            Some(id) => self.window_manager.get(id)?.client_decorations_requested,
            None => self.pending_decorations.get(&key).copied().flatten(),
        }
    }

    /// Stage the size and state `toplevel` will have once `mapped` has run, so
    /// that the client's very first buffer is already the right one instead of
    /// being resized a frame later. That is what it asked for if it was never
    /// mapped, and its window's if it was.
    ///
    /// The size is that of the content, not of the frame.
    fn stage_opening(&mut self, toplevel: &wlr::Toplevel<'_>) {
        let key = crate::wayland::ToplevelKey::new(toplevel.id());
        let window = self
            .wayland
            .window_for(key)
            .and_then(|id| self.window_manager.get(id));
        let (frame, maximized, fullscreen) = match window {
            Some(w) => (w.geometry, w.maximized, w.fullscreen),
            None => {
                let output = self
                    .output_for_pointer()
                    .and_then(|idx| self.outputs.get(&idx));
                let requested = toplevel.requested();
                let placeholder = icedtea_contract::Rectangle {
                    x: 0,
                    y: 0,
                    width: PLACEHOLDER_SIZE.0,
                    height: PLACEHOLDER_SIZE.1,
                };
                let frame = match output {
                    Some(output) if requested.fullscreen => output.geometry,
                    Some(output) if requested.maximized => {
                        layout::maximized_geometry(output.usable, self.config.appearance.snap_gap)
                    }
                    _ => placeholder,
                };
                // Without an output `mapped` grants neither.
                let granted = output.is_some();
                (
                    frame,
                    granted && requested.maximized,
                    granted && requested.fullscreen,
                )
            }
        };
        let opening = Opening {
            frame,
            app_id: toplevel.app_id().unwrap_or_default(),
            fullscreen,
        };
        self.stage_opening_size(key, &opening);
        if let Some(runtime) = self.wayland.runtime() {
            runtime.set_toplevel_maximized(toplevel.id(), maximized);
            runtime.set_toplevel_fullscreen(toplevel.id(), fullscreen);
        }
        self.opening.insert(key, opening);
    }

    /// Stage the size of what `opening` leaves for the content, which is less
    /// under a title bar.
    fn stage_opening_size(&self, key: crate::wayland::ToplevelKey, opening: &Opening) {
        let requested = self.opening_decorations(key);
        let ssd = crate::decoration::has_ssd(&opening.app_id, requested, opening.fullscreen);
        let content = crate::decoration::content_rect(opening.frame, ssd);
        if let Some(runtime) = self.wayland.runtime() {
            runtime.set_toplevel_size(key.0, content.width, content.height);
        }
    }

    /// [`Self::stage_opening`] again, for a client that changes its mind
    /// before it maps. Not before its initial commit, when wlroots aborts on a
    /// configure and `initial_commit` is still to come.
    fn restage_opening(&mut self, key: crate::wayland::ToplevelKey, toplevel: &wlr::Toplevel<'_>) {
        if self.opening.contains_key(&key) {
            self.stage_opening(toplevel);
        }
    }

    /// A client destroyed its toplevel.
    ///
    /// Named `forget_toplevel` rather than `toplevel_destroyed` (task 8):
    /// `wlr::ToplevelHandler::toplevel_destroyed` now exists as a same-named
    /// trait method on `State`, and while the two don't collide (an inherent
    /// method always wins over a trait method of the same name during
    /// resolution, so `self.toplevel_destroyed(key)` would keep working), the
    /// call site inside the trait impl would read as a same-name recursive
    /// call to a reader who can't see that resolution rule. Renaming the
    /// inherent method removes the ambiguity at the source instead of relying
    /// on it being resolved correctly.
    pub fn forget_toplevel(&mut self, toplevel: crate::wayland::ToplevelKey) {
        // Before the early return: a toplevel that dies without ever
        // mapping still had a decoration preference parked for it, and
        // nothing else would ever come to collect it.
        self.pending_decorations.remove(&toplevel);
        self.opening.remove(&toplevel);
        let Some(id) = self.wayland.window_for(toplevel) else {
            return;
        };
        // The window's popups die with it; the model must not outlive them.
        self.forget_popups_of_root(PopupRoot::Window(id));
        self.wayland.forget(id);
        self.forget_window(id);
        self.emit_pending();
    }

    /// A client changed its title.
    ///
    /// The scene sync is not optional bookkeeping: the title is *drawn* now
    /// (`sync_ssd`'s buffer node), so a retitle that only updated the model
    /// would leave the old string on screen until some unrelated geometry
    /// change happened to re-sync the window.
    pub fn toplevel_title_changed(&mut self, toplevel: crate::wayland::ToplevelKey, title: &str) {
        let Some(id) = self.wayland.window_for(toplevel) else {
            return;
        };
        if self
            .window_manager
            .set_title(id, title.to_string())
            .is_some()
        {
            self.sync_window_to_scene(id);
            self.emit_pending();
        }
    }

    /// The topmost model window at `point` (frame space), or `None`.
    ///
    /// The model is the authority on this rather than the scene: the scene
    /// knows nothing about workspaces or minimization. It goes by the order
    /// that the windows are painted in, not by that of focus: with
    /// `raise_on_focus` off, the focused one may be covered.
    pub fn window_at_point(&self, point: (i32, i32)) -> Option<WindowId> {
        self.window_manager.window_at(point).map(|w| w.id)
    }

    /// Have the background cover all outputs, which is known once they have a
    /// mode and changes with them.
    fn fit_background(&self) {
        let (Some(rect), Some(rt)) = (self.background, self.wayland.runtime()) else {
            return;
        };
        let areas = || self.outputs.values().map(|output| output.geometry);
        let left = areas().map(|area| area.x).min().unwrap_or(0);
        let top = areas().map(|area| area.y).min().unwrap_or(0);
        let right = areas().map(|area| area.x + area.width).max().unwrap_or(0);
        let bottom = areas().map(|area| area.y + area.height).max().unwrap_or(0);
        rt.set_rect_size(rect, right - left, bottom - top);
        rt.set_rect_position(rect, left, top);
    }

    pub fn set_background(&mut self, rect: wlr::RectId) {
        self.background = Some(rect);
    }

    pub fn background(&self) -> Option<wlr::RectId> {
        self.background
    }

    /// The scene rect node currently backing `snap_preview`, if any.
    /// Introspection for tests -- mirrors `background()`.
    pub fn snap_preview_rect(&self) -> Option<wlr::RectId> {
        self.snap_preview_rect
    }

    pub fn set_shutdown_source(&mut self, id: wlr::SourceId) {
        self.shutdown_source = Some(id);
    }

    pub fn set_command_receiver(
        &mut self,
        rx: crossbeam_channel::Receiver<crate::dbus::DbCommand>,
    ) {
        self.cmd_rx = Some(rx);
    }

    /// The `SourceId` `fd_ready` compares against to route a wake to
    /// `drain_pending_commands`. See `cmd_wake_source`'s field doc.
    pub fn set_cmd_wake_source(&mut self, id: wlr::SourceId) {
        self.cmd_wake_source = Some(id);
    }

    /// The `SourceId` `fd_ready` compares against to route a wake to
    /// `drain_config_reload`. See `config_reload_wake_source`'s field doc.
    pub fn set_config_reload_wake_source(&mut self, id: wlr::SourceId) {
        self.config_reload_wake_source = Some(id);
    }

    /// The write half `spawn_config_reload` nudges its worker threads with.
    /// See `config_reload_wake`'s field doc for why it lives on `State`
    /// rather than being handed to one worker directly.
    pub fn set_config_reload_wake(&mut self, write: std::os::unix::net::UnixStream) {
        self.config_reload_wake = Some(write);
    }

    /// Keep the receiving half of `render::spawn_wallpaper_decode`'s channel
    /// so [`Self::drain_wallpaper`] has somewhere to read from.
    pub fn set_wallpaper_receiver(
        &mut self,
        rx: crossbeam_channel::Receiver<Option<image::RgbaImage>>,
    ) {
        self.wallpaper_rx = Some(rx);
    }

    /// The `SourceId` `fd_ready` compares against to route a wake to
    /// `drain_wallpaper`. See `wallpaper_wake_source`'s field doc.
    pub fn set_wallpaper_wake_source(&mut self, id: wlr::SourceId) {
        self.wallpaper_wake_source = Some(id);
    }

    /// Keep the wake pipe's write half alive for the process's life. See
    /// `wallpaper_wake`'s field doc (review finding C1) for why this must be
    /// called with the *original*, not a clone -- callers hand
    /// `render::spawn_wallpaper_decode` a `try_clone`d copy instead.
    pub fn set_wallpaper_wake(&mut self, write: std::os::unix::net::UnixStream) {
        self.wallpaper_wake = Some(write);
    }

    /// Apply every D-Bus command that arrived since the last turn.
    ///
    /// Collected before applying, rather than iterated lazily: `handle_command`
    /// takes `&mut self`, and the receiver lives in `self`.
    fn drain_pending_commands(&mut self) {
        let Some(rx) = self.cmd_rx.as_ref() else {
            return;
        };
        let pending: Vec<crate::dbus::DbCommand> = rx.try_iter().collect();
        for cmd in pending {
            self.handle_command(cmd);
        }
    }

    /// Whether a client-initiated interactive grab (`xdg_toplevel.move` /
    /// `xdg_toplevel.resize`) may be honored right now.
    ///
    /// Re-review: the lock. `begin_client_move`/`begin_client_resize` both
    /// run `WindowManager::focus` + `sync_focus_change` before they touch
    /// the drag/resize machines, so an unfocused background client behind
    /// the lock screen could re-pick who owns the keyboard the instant the
    /// session unlocks -- the same hole finding F1 closed for
    /// `request_activate` and click-to-focus.
    ///
    /// Asked in `begin_client_move`/`begin_client_resize` themselves, so that it
    /// holds for xdg and X11 clients alike. It is deliberately *not* unit tested:
    /// with no `wlr::Runtime` attached both bottom out in
    /// `begin_client_move`'s own `pointer_position` guard (see its doc's
    /// "finding 6, testing" note), so a unit test can only ever re-state
    /// this one-line predicate back to itself -- it stays green with both
    /// call sites' gates deleted, which is worse than no test. The real
    /// coverage is the pair of end-to-end tests named on
    /// [`Self::request_move`] and [`Self::request_resize`], which drive the
    /// handlers from a real locked session and are mutation-verified red.
    pub(crate) fn client_grab_requests_allowed(&self) -> bool {
        !self.session_locked
    }

    /// Which `cursor-shape-v1` device kinds this compositor honors.
    ///
    /// Split out of [`State::request_set_shape`] so the policy is testable:
    /// the handler's other half is `wlr::Runtime::set_cursor_shape`, which a
    /// unit test has no runtime to observe, and since `wlr` 0.20.26 the
    /// *who is asking* half is the crate's (it delivers the callback only to
    /// the pointer-focused seat client), leaving this as the only decision
    /// the compositor still makes for itself.
    pub(crate) fn honors_cursor_shape_device(device: wlr::CursorShapeDevice) -> bool {
        device == wlr::CursorShapeDevice::Pointer
    }

    /// The single call site for `wlr::Runtime::set_cursor_shape`: applies
    /// `shape` to the seat cursor, a no-op if there is no seat cursor yet
    /// (see the crate's own doc).
    ///
    /// Since `wlr` 0.20.26 the crate owns everything that used to live
    /// around this call: the shape persists across pointer events instead of
    /// being stomped back to `left_ptr` by `ensure_cursor_image`, the crate
    /// resets it on every pointer-focus change (surface leave, enter, or
    /// client death), and it short-circuits a repeat of the shape already in
    /// force. So there is no mirror field, no per-motion re-assert and no
    /// model-side "who owns the pointer" tracking left to keep in step --
    /// `wlr::Runtime::cursor_shape` is the one true reading.
    fn apply_cursor_shape(&mut self, shape: wlr::CursorShape) {
        if let Some(rt) = self.wayland.runtime() {
            rt.set_cursor_shape(shape);
        }
        // A shape request means a visible cursor: something (a client with
        // pointer focus, or the session lock path above) just named the
        // image, so the pre-first-motion `Hidden` reading no longer holds.
        self.cursor_visible = true;
    }

    /// M7: re-derive `touch_active` from the live seat touch state. The
    /// up/inject arms call this rather than clearing unconditionally: other
    /// points may still be down (multi-touch), and only the seat knows.
    /// Without a runtime there is no seat to ask, which in production is
    /// impossible on these paths (touch input implies a live seat) and in
    /// unit tests means "no points": both read `false`.
    fn refresh_touch_active(&mut self) {
        self.touch_active = self
            .wayland
            .runtime()
            .and_then(|rt| rt.touch_state())
            .is_some_and(|s| !s.points.is_empty());
    }

    /// M7: record one observed cursor position and refresh the visibility
    /// mirror alongside it. Called from every pointer path that carries a
    /// position (motion, button): the crate applies the cursor image before
    /// it emits either (`ensure_cursor_image`), so an observed position
    /// normally means a showing image -- but the live `cursor_state` read
    /// below is authoritative when a runtime exists, and without one (unit
    /// tests) `true` is the only sane reading of "the pointer moved".
    fn note_cursor_at(&mut self, pointer: (i32, i32)) {
        self.cursor_pos = Some(pointer);
        self.cursor_visible = self
            .wayland
            .runtime()
            .and_then(|rt| rt.cursor_state())
            .map(|s| s.image != wlr::CursorImage::Hidden)
            .unwrap_or(true);
    }

    /// M7: fold one decoded switch toggle into the session feed. The same
    /// function the live `switch_toggled` handler calls after resolving the
    /// pair from the runtime aggregate, and the test-only
    /// `InjectSwitchToggle` arm calls with a synthesized pair -- one path
    /// for both, so the hook-driven e2e proves the production fold.
    ///
    /// The lid reading is what the session consumes; non-lid switches ride
    /// along with `lid_closed: false` so the toggle itself stays visible on
    /// the feed. This deliberately does NOT drive `session_locked`: that
    /// flag gates focus reconciliation while a lock *surface* holds the
    /// session, and a lid position is a power signal for the session to act
    /// on, not a lock-surface assertion.
    fn apply_switch_toggle(&mut self, switch_type: wlr::SwitchType, on: bool) {
        let lid_closed = matches!(switch_type, wlr::SwitchType::Lid) && on;
        self.emit(Event::SwitchToggled { lid_closed });
        self.emit_pending();
    }

    /// M7 consumer half of the pointer-constraint gate: whether the focused
    /// surface currently carries a LOCKED constraint.
    ///
    /// The crate enforces lock/confine itself before any `pointer_motion`
    /// reaches this model (a locked cursor is frozen outright, so no motion
    /// event arrives at all; a confined one arrives already clamped), which
    /// is why this reads as redundant on the motion path -- and that is
    /// exactly the point: the model must never advance focus, hover, drag
    /// or resize on motion a lock froze, no matter which dispatch source
    /// delivered it. Confined constraints need no model gate: the clamped
    /// position they carry is already a legal model position.
    ///
    /// Anything without a runtime, without focus, or without a live
    /// constraint reads "unlocked": the gate only ever closes on a positive
    /// live read, never on a miss.
    fn pointer_locked_for_focus(&self) -> bool {
        let Some(focused) = self.focused_id() else {
            return false;
        };
        let Some(key) = self.wayland.toplevel_for(focused) else {
            return false;
        };
        let Some(rt) = self.wayland.runtime() else {
            return false;
        };
        rt.constraint_state_for_surface(wlr::ConstraintSurface::Toplevel(key.0))
            .is_some_and(|s| s.constraint_type == wlr::ConstraintType::Locked)
    }

    /// Raise `id`'s attention hint -- but only if the hint is one the user
    /// can ever answer.
    ///
    /// Finding F6: `WindowManager::focus` is what clears an attention hint,
    /// and it *refuses an unmapped window outright*. So flagging an unmapped
    /// target produced a hint that nothing could ever take back: the shell
    /// would show it until the window either mapped and was focused, or was
    /// destroyed. Both refusal paths (`request_activate` and
    /// `xwayland_request_activate`) route through here, so a request aimed at
    /// a window with no client on screen is dropped with a debug log rather
    /// than turned into permanent shell noise.
    ///
    /// Minimized and off-workspace targets are still flagged: those are
    /// answerable -- restoring or switching to them clears the hint (see
    /// `set_minimized_and_reconcile` and `switch_workspace`) -- and they are
    /// precisely the cases the hint exists for.
    fn raise_attention_if_answerable(&mut self, id: WindowId) {
        if !self.window_manager.get(id).is_some_and(|w| w.mapped) {
            tracing::debug!(
                ?id,
                "not flagging attention on an unmapped target; focus could never clear it"
            );
            return;
        }
        self.window_manager.set_attention(id, true);
    }
}

// --- Compositor library handlers ---
//
// Every method below runs underneath an `extern "C"` frame: a panic escaping
// one aborts the process rather than failing anything. So there is no
// `unwrap`, no `expect`, no `assert!`, and no indexing in any of these
// bodies — a condition that cannot be handled is recorded in `State` and
// acted on once control is back on the loop.

/// How many entries `commit_log` and `damage_log` each keep: newest wins,
/// oldest past the cap is dropped, so a long session cannot grow either
/// without bound.
const COMMIT_LOG_CAP: usize = 64;

/// For how long the settings app can hold back the shortcuts to record one before the user is
/// told that something does.
const RECORDING_TAKES: std::time::Duration = std::time::Duration::from_secs(10);

/// The settings app records a shortcut, or has stopped a moment ago.
struct Recording {
    /// How long it did, but for the last time.
    before: std::time::Duration,
    /// Since when it does, or does not.
    since: std::time::Instant,
    is_on: bool,
    /// Whether a key was pressed with a modifier. Without one it may be mere typing.
    has_shortcut: bool,
}

/// A pause that is shorter than this does not end a recording, or a program could make one in time.
const RECORDING_PAUSES: std::time::Duration = std::time::Duration::from_secs(2);

impl State {
    /// Push one commit-family delivery onto `commit_log`, dropping the
    /// oldest entry past the cap so the log stays bounded over a session.
    /// `Vec::remove(0)` is linear, but the cap is [`COMMIT_LOG_CAP`] and
    /// this fires at most a few times per commit -- unmeasurable against
    /// the commit itself.
    fn record_commit(&mut self, id: wlr::OutputId, ev: CommitEvent) {
        self.commit_log.push((id, ev));
        if self.commit_log.len() > COMMIT_LOG_CAP {
            self.commit_log.remove(0);
        }
    }

    /// Push one damage delivery onto `damage_log`, dropping the oldest
    /// entry past the cap -- the same [`COMMIT_LOG_CAP`] bound
    /// `record_commit` keeps, for the same reason.
    fn record_damage(&mut self, id: wlr::OutputId, extents: wlr::Box2D) {
        self.damage_log.push((id, extents));
        if self.damage_log.len() > COMMIT_LOG_CAP {
            self.damage_log.remove(0);
        }
    }
}

impl wlr::OutputHandler for State {
    fn new_output(&mut self, output: &wlr::Output<'_>) {
        let Some(runtime) = self.wayland.runtime().cloned() else {
            return;
        };
        let name = output.name().unwrap_or_default();
        let saved = self.config.displays.iter().find(|d| d.name == name);
        let is_disabled = saved.is_some_and(|saved| !saved.enabled);
        // Renderer before enable: the DRM backend's enabling commit needs a
        // framebuffer, which wlroots can only allocate once the output has
        // its renderer/allocator. Nested backends tolerate either order,
        // which is how enable-first survived until the first real-DRM boot.
        if let Err(err) = runtime.init_output(output) {
            // Nor would it have one later, so it is not known as one that can be lit.
            tracing::error!(?err, "could not give output a renderer");
            return;
        }
        // Off until it is known to be on.
        let off = OffOutput {
            name: name.clone(),
            why: match is_disabled {
                true => OffReason::Disabled,
                false => OffReason::Failed,
            },
            told: (0, 0),
        };
        self.off_outputs.insert(output.id(), off);
        self.outputs_changed = true;

        // The saved `DisplayConfig` of this connector is applied before the
        // geometry/scene sequence below reads the output's resulting box.
        //
        // One that is saved as disabled stays dark. But the output of a nested or
        // headless backend, which nobody sees by itself, has no modes to choose
        // from, and one that never had any cannot be enabled by a client that names
        // none, as `wlr-randr --on` does: that is lit for a moment.
        let mut scale = None;
        if !is_disabled || output.modes().is_empty() {
            match self.light_output(output, &name) {
                Ok(lit) => scale = Some(lit),
                Err(err) => tracing::error!(%err, %name, "could not enable output"),
            }
        }
        if is_disabled {
            // It may be on from before us.
            match output.disable() {
                Ok(()) => scale = None,
                // It is on, then, and has to show something (review finding #12).
                Err(err) => {
                    tracing::error!(%err, %name, "could not disable output per persisted config; keeping it live");
                    if scale.is_none() {
                        scale = self.light_output(output, &name).ok();
                    }
                }
            }
        }
        let Some(scale) = scale else {
            // It has no box, and stays out of the active set: a 0x0 phantom there
            // would take new windows. See `settle_stand_in` for if it is the only one.
            self.tell_outputs(&runtime);
            return;
        };

        let (width, height) = output.size();
        let fallback = icedtea_contract::Rectangle {
            x: 0,
            y: 0,
            width,
            height,
        };
        self.adopt_output(&runtime, output.id(), name, scale, fallback);
        // It needs its own wallpaper node, the windows and panels that had no
        // output (review finding M5b) come to it, and every client of the
        // output manager is to see it.
        self.settle_outputs(&runtime);

        // M7: refresh the input mirrors against the new output set. The
        // cursor<->layout attachment itself is crate-owned (`create_seat`
        // attaches the cursor to the layout; per-output pinning via
        // `map_cursor_to_output` is deliberately NOT done here -- on a
        // multi-output layout it would strand the cursor on the newest
        // output, and the whole-layout attach already covers every
        // head). What this refreshes is the model's reading: a cursor
        // image applied before this output existed, or touch points down
        // across the hotplug.
        self.cursor_visible = runtime
            .cursor_state()
            .map(|s| s.image != wlr::CursorImage::Hidden)
            .unwrap_or(self.cursor_visible);
        self.refresh_touch_active();
    }

    fn frame(&mut self, output: &wlr::Output<'_>) {
        self.frames += 1;
        // See `pending_test_action`'s own doc: this is the only place
        // after boot with a live `&wlr::Output` to run a deferred test
        // probe on. `take` first so a rejected probe still consumes the
        // pending entry rather than retrying forever against every future
        // frame of every output -- except a scale probe for a *different*
        // output, which is re-stashed to keep waiting for its own frame.
        if let Some(action) = self.pending_test_action.take() {
            match action {
                TestAction::Scale(oid, scale, reply) => {
                    if oid != output.id() {
                        // A different output framed first: keep waiting for
                        // the right one rather than dropping the probe.
                        self.pending_test_action = Some(TestAction::Scale(oid, scale, reply));
                    } else {
                        if let Err(err) = output.set_scale(scale) {
                            tracing::warn!(?err, "SetOutputScaleForTest: live scale rejected");
                        }
                        let _ = reply.send(true);
                    }
                }
                // The damage stimulus for the round-trip test. The move
                // needs an image: an 8x8 linear ARGB8888 buffer off the
                // runtime's own allocator, exactly as the `wlr` crate's
                // `output_feedback.rs` harness builds its cursor. The
                // cursor is destroyed in the same frame (a `Drop` that frees
                // would race wlroots' teardown ordering, so the crate
                // deliberately has none). The move's damage alone earns no
                // further headless frame, so kick one explicitly for the
                // output that moved -- that follow-up is what the test's
                // "subsequent frame commits" asserts on. The report
                // snapshots `frames`/`commit_log` at the move, so
                // "subsequent" is anchored to the stimulus, not to boot.
                TestAction::CursorMove {
                    x,
                    y,
                    kicked,
                    reply,
                } => {
                    let mut moved = false;
                    if let Some(rt) = self.wayland.runtime() {
                        if let Some(alloc) = rt.allocator_ref() {
                            let fmt =
                                wlr::DrmFormat::new(wlr::FourCc::ARGB8888, [wlr::Modifier::LINEAR]);
                            match alloc.create_buffer(8, 8, &fmt) {
                                Ok(buf) => {
                                    if let Some(mut cursor) = output.create_cursor() {
                                        let image: &wlr::Buffer = &buf;
                                        cursor.set_buffer(image, 1, 1);
                                        moved = cursor.move_to(x, y);
                                        cursor.destroy();
                                    } else {
                                        tracing::warn!(
                                            "MoveOutputCursorForTest: no cursor for output; move skipped"
                                        );
                                    }
                                }
                                Err(err) => {
                                    tracing::warn!(
                                        ?err,
                                        "MoveOutputCursorForTest: cursor buffer rejected"
                                    );
                                }
                            }
                        } else {
                            tracing::warn!(
                                "MoveOutputCursorForTest: no allocator; cursor move skipped"
                            );
                        }
                    } else {
                        tracing::warn!("MoveOutputCursorForTest: no runtime; cursor move skipped");
                    }
                    output.schedule_frame();
                    let _ = reply.send(crate::dbus::DamageProbeReport {
                        moved,
                        kicked,
                        frames: self.frames,
                        commits: self.commit_log.len(),
                    });
                }
                // The request-state round-trip test's stimulus. Stages a
                // scale and transform that DIFFER from the live output's own
                // (headless boots at 1.0/`Normal`) on a fresh transaction --
                // staging without committing changes nothing on the output;
                // the mask alone is what `output_state_requested` records --
                // emits the `request_state` signal through wlroots, then
                // drops the transaction uncommitted. The differing values are
                // load-bearing, not decorative: wlroots'
                // `wlr_output_send_request_state` filters the staged mask
                // through `output_compare_state` and SKIPS the emission
                // entirely when nothing differs (staging the live 1.0 scale
                // round-trips `Ok` yet delivers nothing). A rejected emission
                // is warned and reported, never panicked: this runs on the
                // dispatch path, where a panic aborts through C.
                TestAction::RequestState { kicked, reply } => {
                    let mut staged = output.state();
                    staged.set_scale(2.0);
                    staged.set_transform(wlr::Transform::Flipped180);
                    let fields = staged.committed_fields();
                    let emitted = match output.send_request_state(&staged) {
                        Ok(()) => true,
                        Err(err) => {
                            tracing::warn!(?err, "EmitRequestStateForTest: emission rejected");
                            false
                        }
                    };
                    let _ = reply.send(crate::dbus::RequestStateProbeReport {
                        emitted,
                        id: output.id(),
                        fields,
                        kicked,
                    });
                }
            }
        }
        // It would show what is not to be seen. It is asked for again once locked.
        if self.lock_is_missing() {
            return;
        }
        let Some(runtime) = self.wayland.runtime() else {
            return;
        };
        let stuck = self.stuck_output_for_test.lock();
        if stuck.is_ok_and(|stuck| stuck.is_some() && stuck.as_deref() == output.name().as_deref())
        {
            return;
        }
        // A rejected commit is routine — wlroots rejects one when nothing
        // changed — so it is logged at debug and never escalated.
        match runtime.commit_output(output) {
            Ok(_) => self.output_painted(output.id()),
            Err(err) => tracing::debug!(?err, "scene commit rejected"),
        }
    }

    fn destroyed(&mut self, id: wlr::OutputId) {
        // One that is off can be unplugged too. A reconnected connector of the
        // same name must not find the dead id.
        let off = self.off_outputs.remove(&id);
        let mut name = off.map(|off| off.name);
        self.outputs_changed = true;
        self.stand_in.retain(|other| *other != id);
        self.forget_commits(id);
        // `remove` on an unknown id, not indexing: this can name an output
        // this handler was never told about (see the library's own docs), and
        // a panic here aborts.
        if let Some(index) = self.output_ids.remove(&id)
            && let Some(dead) = self.outputs.remove(&index)
        {
            self.output_is_gone(&dead);
            name = Some(dead.name);
        }
        if let Some(name) = name
            && !self.config.displays.iter().any(|saved| saved.name == name)
        {
            self.arrangement.forget(&name);
        }
        // Its panels and windows go to one that is left, and so do those that come next. Even
        // when the id was unknown to us: the output is gone from wlroots' layout regardless,
        // and a bound manager client must see the shrunk head set.
        if let Some(runtime) = self.wayland.runtime().cloned() {
            self.settle_outputs(&runtime);
        }
    }

    fn output_configuration_applied(&mut self, heads: Vec<wlr::AppliedHead>) {
        // The crate has already committed each head and applied its layout
        // position by the time this runs (see the trait doc); our job is to
        // re-derive geometry from the new layout, migrate any window off an
        // output that shrank or went dark, persist the result, and
        // re-advertise. Never block on redb here -- `spawn_config_save` does
        // the write off-loop.
        let Some(runtime) = self.wayland.runtime().cloned() else {
            return;
        };

        let asked = self.asked(&runtime, &heads);
        let has_moved = self.arrangement.ask(&asked);
        let is_moved = |name: &str| {
            let asked = asked.iter().find(|asked| asked.name == name);
            has_moved && asked.is_some_and(Asked::is_moved)
        };

        // Review finding #5 (interactive guard): whether any head in THIS
        // batch is being enabled. A disable that would empty `self.outputs` is
        // only safe to honor when some other head in the same atomic apply is
        // enabling to replace it; otherwise refusing the disable is the only
        // thing standing between the session and an unrecoverable black screen.
        let batch_enables = heads.iter().any(|h| h.enabled);

        // A client has to say something of every output, so it repeats what is told of those
        // that it does not mean. So what is stored are the heads that say something new of
        // what is on now. If none does, that is what the client means: keep it all like this.
        // But not before it is known what was saved: what is on now is not what it was meant
        // to be then.
        let mut stored: Vec<&str> = heads
            .iter()
            .filter(|head| {
                self.is_news(&runtime, head) || head.name.as_deref().is_some_and(is_moved)
            })
            .filter_map(|head| head.name.as_deref())
            .collect();
        let keeps_all =
            stored.is_empty() && !asked.iter().any(Asked::is_moved) && self.displays_loaded;
        if keeps_all {
            stored = heads.iter().filter_map(|h| h.name.as_deref()).collect();
        }

        for head in &heads {
            let Some(head_name) = head.name.as_deref() else {
                continue;
            };
            // name -> our output index (via the name recorded in `new_output`).
            let index = match self
                .outputs
                .iter()
                .find(|(_, o)| o.name == head_name)
                .map(|(i, _)| *i)
            {
                Some(index) => index,
                None => {
                    // It was off. If it is being enabled, `wlr` has lit it: take
                    // it in. If not, it stays off. It may only be powered off, and is
                    // disabled from now on if that is what the client means.
                    if !head.enabled {
                        let mut off = self.off_outputs.values_mut();
                        let off = off.find(|off| off.name == head_name);
                        if let Some(off) = off.filter(|_| keeps_all) {
                            off.why = OffReason::Disabled;
                        }
                    } else if let Some(oid) = self.take_disabled_output(head_name) {
                        let has_mode = head.width > 0 && head.height > 0;
                        let (width, height) = match has_mode {
                            true => (head.width, head.height),
                            false => (1920, 1080),
                        };
                        let fallback = icedtea_contract::Rectangle {
                            x: head.x,
                            y: head.y,
                            width,
                            height,
                        };
                        let scale = f64::from(head.scale);
                        let name = head_name.to_string();
                        self.adopt_output(&runtime, oid, name, scale, fallback);
                    }
                    continue;
                }
            };

            let old_geometry = self.outputs.get(&index).map(|o| o.geometry);

            if head.enabled {
                let mut stand_in = self.stand_in.iter().copied();
                if let Some(id) = stand_in.find(|id| self.output_ids.get(id) == Some(&index)) {
                    if !stored.contains(&head_name) {
                        continue;
                    }
                    // The user wants it like this, and so wants it.
                    self.stand_in.retain(|other| *other != id);
                }
                // Re-derive from the layout box wlroots just committed; fall
                // back to the head's own reported mode/position, then to the
                // prior box, so the output is never collapsed to nothing.
                let oid = self
                    .output_ids
                    .iter()
                    .find(|(_, i)| **i == index)
                    .map(|(id, _)| *id);
                let geometry = oid
                    .and_then(|oid| runtime.output_layout_box(oid))
                    .map(|(x, y, w, h)| icedtea_contract::Rectangle {
                        x,
                        y,
                        width: w,
                        height: h,
                    })
                    .or_else(|| {
                        (head.width > 0 && head.height > 0).then_some(icedtea_contract::Rectangle {
                            x: head.x,
                            y: head.y,
                            width: head.width,
                            height: head.height,
                        })
                    })
                    .or(old_geometry);
                if let (Some(surface), Some(geometry)) = (self.outputs.get_mut(&index), geometry) {
                    surface.geometry = geometry;
                    surface.scale = f64::from(head.scale);
                    // `arrange_layers`/exclusive zones recompute `usable`;
                    // reset it to the full box for now, exactly as a fresh
                    // `create_output` does.
                    surface.usable = geometry;
                }
                // The windows follow once the whole batch has been re-derived
                // (review finding #10), not per enabled head here.
            } else {
                // Disabled. Guard (review finding #5): never let a config
                // empty the active set. Refuse this disable when it would drop
                // `self.outputs` to zero AND no other head in this atomic
                // apply is enabling to replace it -- an empty `self.outputs`
                // collapses window placement/migrate/reclaim to an early return
                // and leaves a black screen with no way to recover. The head
                // is lit again: `wlr` has switched it off by now.
                if self.disable_would_strand_session(index, batch_enables) {
                    tracing::warn!(
                        %head_name,
                        "refusing to disable the last active output; keeping >=1 enabled to avoid a black screen"
                    );
                    // Review finding #6: mark it so the persist step below does
                    // not record enabled=false (0x0 mode) for the output we just
                    // kept live -- that would lose its saved mode/scale/
                    // transform/position on the next boot.
                    stored.retain(|name| *name != head_name);
                    if let Some(id) = self.relight_output(&runtime, index, head_name) {
                        let why = match self.stand_in.contains(&id) {
                            true => OffReason::Disabled,
                            false => OffReason::Failed,
                        };
                        self.output_went_off(id, head_name.to_string(), why);
                        // Have it tried again.
                        self.outputs_changed = true;
                    }
                    continue;
                }
                let found = self.output_ids.iter().find(|(_, i)| **i == index);
                if let Some(id) = found.map(|(id, _)| *id) {
                    self.output_went_off(id, head_name.to_string(), OffReason::Disabled);
                }
            }
        }

        // Persist: upsert these heads into `config.displays`, then write off-loop.
        let is_stored = |head: &wlr::AppliedHead| {
            let name = head.name.as_deref();
            name.is_some_and(|name| stored.contains(&name))
        };
        let heads_to_persist: Vec<wlr::AppliedHead> = heads
            .iter()
            .filter(|head| is_stored(head))
            .cloned()
            .collect();
        self.upsert_displays_from_heads(&heads_to_persist);
        let mut saved: Vec<String> = stored.iter().map(|name| (*name).to_string()).collect();
        if !self.displays_loaded {
            // A tool may insist on what it wants whenever it is told of anything else.
            let is_again = self.asked_unread.last().is_some_and(|last| {
                let what = |it: &Asked| (it.name.clone(), it.size, it.place);
                last.iter().map(what).eq(asked.iter().map(what))
            });
            if asked.iter().any(Asked::is_moved) && !is_again {
                self.asked_unread.push(asked);
            }
        } else if !stored.is_empty() {
            saved.extend(self.save_the_others(&runtime, &heads));
            saved.extend(self.save_places(&asked));
        }
        self.spawn_config_save(&saved);

        // Now that every head has been re-derived (review finding #10).
        self.settle_outputs(&runtime);
    }

    /// A client requested an output power mode: power the output off
    /// ([`wlr::PowerMode::Off`]) or back on ([`wlr::PowerMode::On`]).
    /// Off mirrors `output_configuration_applied`'s disable branch for this
    /// id. On lights what was powered off, or could not be lit before, and not
    /// what the user disabled: that idle tools power on every output they know of
    /// is not the user's wish. The
    /// strand guard is honored with `batch_enables = false`: a lone power
    /// request names no batch enabling to replace the output, so powering
    /// off the last active output is refused exactly like the interactive
    /// path refuses it. Unknown modes never arrive (`wlr` misses them to
    /// `None` upstream); the wildcard arm exists only because the enum is
    /// non-exhaustive. No unwrap/expect/assert/indexing: same dispatch
    /// path, same abort-through-C rule as the commit arms.
    fn output_power_mode_requested(&mut self, output: wlr::OutputId, mode: wlr::PowerMode) {
        match mode {
            wlr::PowerMode::Off => {
                let Some(runtime) = self.wayland.runtime().cloned() else {
                    return;
                };
                // Index via `output_ids`: an unknown or already-disabled id
                // simply has no model state to drop. Name and geometry come
                // from the active surface -- no `AppliedHead` is needed, so
                // the disable branch mirrors cleanly.
                let Some(index) = self.output_ids.get(&output).copied() else {
                    return;
                };
                let Some(surface) = self.outputs.get(&index) else {
                    return;
                };
                let head_name = surface.name.clone();
                if self.disable_would_strand_session(index, false) {
                    tracing::warn!(
                        %head_name,
                        "refusing to power off the last active output; keeping >=1 enabled to avoid a black screen"
                    );
                    return;
                }
                // `wlr` only passes the request on.
                if let Some(Err(err)) = runtime.output(output).map(|out| out.disable()) {
                    tracing::error!(%err, %head_name, "cannot power off the output");
                    return;
                }
                self.output_went_off(output, head_name, OffReason::PoweredOff);
                self.settle_outputs(&runtime);
            }
            wlr::PowerMode::On => {
                let Some(runtime) = self.wayland.runtime().cloned() else {
                    return;
                };
                let Some(OffOutput { name, why, .. }) = self.off_outputs.get(&output).cloned()
                else {
                    return;
                };
                if why == OffReason::Disabled {
                    tracing::info!(%name, "not powering on an output that the user disabled");
                    return;
                }
                match self.light_and_adopt(&runtime, output, &name) {
                    Some(Ok(())) => {}
                    Some(Err(err)) => {
                        tracing::error!(%err, %name, "cannot power on the output");
                        return;
                    }
                    None => return,
                }
                self.settle_outputs(&runtime);
            }
            _ => {}
        }
    }

    /// An output state committed: record the staged-field mask plus wlroots'
    /// commit timestamp under the output's id, then -- only when the commit
    /// staged a MODE -- re-derive that output's geometry through the same
    /// layout path `output_configuration_applied`'s enabled branch uses and
    /// settle the scene behind it. This fires for every commit, including
    /// ones this compositor did not make (backend-driven mode repair, for
    /// instance): it is observation, not a veto point, so nothing here
    /// stages new state or recommits -- only the model is brought back in
    /// step with what wlroots already applied. No unwrap/expect/assert/
    /// indexing: this runs on the dispatch path, where a panic aborts
    /// through C.
    fn output_committed(
        &mut self,
        output: &wlr::Output<'_>,
        fields: wlr::CommittedFields,
        when: std::time::Duration,
    ) {
        self.last_commit.insert(output.id(), (fields, when));
        self.record_commit(output.id(), CommitEvent::Commit { fields, when });
        if fields.contains(wlr::CommittedFields::MODE)
            || fields.contains(wlr::CommittedFields::TRANSFORM)
        {
            self.reshaped.push(output.id());
        }
        if !fields.contains(wlr::CommittedFields::MODE) {
            return;
        }
        let Some(runtime) = self.wayland.runtime().cloned() else {
            return;
        };
        let oid = output.id();
        // Mirror `output_configuration_applied`'s enabled branch: id -> our
        // index via `get` (an unknown id simply has no model state to
        // re-derive), geometry from the layout box wlroots just committed,
        // falling back to the prior box so the output is never collapsed to
        // nothing. Deliberately no other fallback: inventing a box from the
        // live size here would be a new geometry path, not the mirror.
        let Some(index) = self.output_ids.get(&oid).copied() else {
            return;
        };
        let old_geometry = self.outputs.get(&index).map(|o| o.geometry);
        let geometry = runtime
            .output_layout_box(oid)
            .map(|(x, y, w, h)| icedtea_contract::Rectangle {
                x,
                y,
                width: w,
                height: h,
            })
            .or(old_geometry);
        if let (Some(surface), Some(geometry)) = (self.outputs.get_mut(&index), geometry) {
            surface.geometry = geometry;
            // `arrange_layers`/exclusive zones recompute `usable`; reset it
            // to the full box for now, exactly as a fresh `create_output`
            // and the applied-config handler do.
            surface.usable = geometry;
        } else {
            return;
        }
        // Mirror the settle sequence `output_configuration_applied` runs
        // after re-deriving: a mode change can shrink an output and strand
        // windows, so reclaim against the fully-updated geometry, recompute
        // exclusive zones, and re-run the scene sequence a hotplug runs. The other outputs are
        // looked at once this turn is over: this may be a part of what a client applies, and
        // where they are is yet to be compared to what clients were told before.
        self.outputs_moved = true;
        self.fit_outputs();
    }

    /// An output state is about to commit: record the staged-field mask plus
    /// wlroots' timestamp under the output's id, exactly as
    /// `output_committed` does. Staged, not yet applied -- so unlike the
    /// commit arm there is no geometry to re-derive here; the commit that
    /// follows (same emission order, same mask) overwrites this entry with
    /// the applied view. No unwrap/expect/assert/indexing: same dispatch
    /// path, same abort-through-C rule.
    fn output_precommitted(
        &mut self,
        output: &wlr::Output<'_>,
        fields: wlr::CommittedFields,
        when: std::time::Duration,
    ) {
        self.last_commit.insert(output.id(), (fields, when));
        self.record_commit(output.id(), CommitEvent::Pre { fields, when });
    }

    /// An output reported damage: record the damaged region's extents under
    /// the output's id. Record only -- this must not touch the render loop
    /// (the frame callback commits the scene on its own schedule). No
    /// unwrap/expect/assert/indexing: same dispatch path, same
    /// abort-through-C rule as the commit arms above.
    fn output_damaged(&mut self, output: &wlr::Output<'_>, damage: wlr::Region) {
        let extents = damage.extents();
        self.last_damage.insert(output.id(), extents);
        self.record_damage(output.id(), extents);
        tracing::debug!(?damage, "output damaged");
    }

    /// A client bound this output's global. Notification-only (see the trait
    /// doc): there is nothing to stash here, only a trace for anyone reading
    /// logs. No unwrap/expect/assert/indexing.
    fn output_bound(&mut self, output: &wlr::Output<'_>) {
        tracing::info!("client bound output global");
        let _ = output;
    }

    /// A client requested an output state change: record the requested field
    /// mask under the output's id. Mask only -- a literal apply from a mask
    /// is impossible; the full apply lives in
    /// `output_configuration_applied`. No unwrap/expect/assert/indexing.
    fn output_state_requested(&mut self, output: &wlr::Output<'_>, fields: wlr::CommittedFields) {
        self.last_request.insert(output.id(), fields);
        tracing::info!(
            ?fields,
            "client requested output state (mask only; full apply lives in output_configuration_applied)"
        );
    }

    /// A `gamma-control-v1` client set (or wlroots otherwise changed) this
    /// output's gamma ramp. Notification-only (see the trait doc):
    /// `Runtime::create_gamma_control_manager` wires the manager straight
    /// into the scene, which applies the ramp (or rejects it) on its own
    /// commit path before this ever runs -- there is nothing to stash or
    /// apply here, only a trace for anyone reading logs.
    fn gamma_control_changed(&mut self, output: wlr::OutputId) {
        tracing::debug!(?output, "gamma ramp changed");
    }
}

impl wlr::FdHandler for State {
    fn fd_ready(
        &mut self,
        source: wlr::SourceId,
        fd: std::os::fd::BorrowedFd<'_>,
        _readiness: wlr::Readiness,
    ) {
        // Drain whatever byte(s) woke this source before acting on it, for
        // every arm below: libwayland's loop is level-triggered, so a
        // handler that leaves data behind is called again every turn
        // forever.
        let mut buf = [0u8; 32];
        if Some(source) == self.shutdown_source {
            let _ = rustix::io::read(fd, &mut buf);
            tracing::info!("shutdown signal received");
            self.quitting = true;
            return;
        }
        if Some(source) == self.cmd_wake_source {
            let _ = rustix::io::read(fd, &mut buf);
            self.drain_pending_commands();
            return;
        }
        if Some(source) == self.config_reload_wake_source {
            let _ = rustix::io::read(fd, &mut buf);
            self.drain_config_reload();
            return;
        }
        if Some(source) == self.wallpaper_wake_source {
            let _ = rustix::io::read(fd, &mut buf);
            self.drain_wallpaper();
            return;
        }
        if Some(source) == self.icon_wake_source {
            let _ = rustix::io::read(fd, &mut buf);
            self.drain_title_icons();
        }
        if self.lock_screen.is_timer(source) {
            let _ = rustix::io::read(fd, &mut buf);
            self.lock_timer_fired();
        }
    }
}

impl State {
    /// Whether this compositor was to come up locked and did not.
    pub(crate) fn lock_is_missing(&self) -> bool {
        self.lock_screen.boot_lock_is_missing()
    }
}

impl wlr::LoopHandler for State {
    fn should_stop(&mut self) -> bool {
        self.turns += 1;
        // The request was the first thing the loop had to serve. No client got
        // to do anything yet, and none may.
        if self.lock_is_missing() {
            return true;
        }
        #[cfg(test)]
        if !self.output_ids.is_empty()
            && let Some(then) = self.in_loop.take()
        {
            then(self);
        }
        self.reshaped.clear();
        self.follow_moved_outputs();
        self.settle_stand_in();
        // Not called from C — this is the one handler that may panic safely —
        // but it is still not a place to. `fd_ready`'s `cmd_wake_source` and
        // `config_reload_wake_source` arms above are what actually pull the
        // loop out of a blocked `dispatch(-1)` the instant either channel
        // has something; these two calls are a backstop that runs on every
        // turn regardless of *why* it woke, so a command or reload result
        // is never left sitting past whatever else already woke the loop
        // for an unrelated reason (a frame, input, the shutdown source).
        self.drain_pending_commands();
        self.drain_config_reload();
        // Review finding I3: the wallpaper decode channel gets the same
        // per-turn backstop as the other two, for the same reason -- a
        // result that arrived while something unrelated woke the loop must
        // not sit past this turn just because it wasn't *this* wake source.
        self.drain_wallpaper();
        self.drain_title_icons();
        self.tell_of_inhibitors();
        self.keep_grip_cursor();
        self.quitting
    }
}

impl wlr::ToplevelHandler for State {
    fn surface_mapped(&mut self, id: wlr::SurfaceId) {
        self.lock_surface_mapped(id);
    }

    fn surface_unmapped(&mut self, id: wlr::SurfaceId) {
        self.lock_surface_gone(id);
    }

    fn surface_destroyed(&mut self, id: wlr::SurfaceId) {
        self.lock_surface_gone(id);
    }

    fn new_toplevel(&mut self, toplevel: &wlr::Toplevel<'_>) {
        // Nothing is created in the model yet: at this point the client has
        // sent no buffer and no size, and it may never map at all. The model
        // row is created on `mapped`, which is the first moment a window
        // genuinely exists on screen — and the moment the smithay
        // implementation's `new_toplevel` was standing in for.
        let _ = toplevel;
    }

    fn initial_commit(&mut self, toplevel: &wlr::Toplevel<'_>) {
        // xdg-shell requires a configure here; `stage_opening` has what is in
        // it.
        let key = crate::wayland::ToplevelKey::new(toplevel.id());
        let app_id = toplevel.app_id().unwrap_or_default();
        // Review finding L1: this is also the first -- and only -- moment
        // before the client's first frame at which both halves of the
        // decoration answer are known: the app-id (from `toplevel`) and any
        // preference the client stated on its decoration object (parked in
        // `pending_decorations`, since `set_mode` precedes this commit).
        // Answering here rather than from `request_decoration_mode` is what
        // makes the client's *first* decoration configure the correct one:
        // an earlier `set_decoration_mode` is staged rather than sent, and
        // staging is last-write-wins, so this overwrites the provisional
        // answer instead of adding a second configure after it.
        let requested = self.opening_decorations(key);
        let ssd = crate::decoration::has_ssd(&app_id, requested, false);
        self.wayland.set_decoration_mode(
            key,
            if ssd {
                wlr::DecorationMode::ServerSide
            } else {
                wlr::DecorationMode::ClientSide
            },
        );
        self.stage_opening(toplevel);
    }

    fn mapped(&mut self, toplevel: &wlr::Toplevel<'_>) {
        let id = toplevel.id();
        let key = crate::wayland::ToplevelKey::new(id);
        self.opening.remove(&key);
        if let Some(window_id) = self.wayland.window_for(key) {
            // Remapped after an unmap: the model row survived, so this is a
            // visibility change rather than a new window. Task 14: the
            // model itself now tracks that state, so flip it back before
            // syncing -- otherwise `is_visible`/`alt_tab_entries` would keep
            // treating a window the client just remapped as still absent.
            tracing::info!(?id, ?window_id, "toplevel remapped");
            self.window_manager.set_mapped(window_id, true);
            self.sync_window_to_scene(window_id);
            let was = self.window_manager.get(window_id).map(|w| w.geometry);
            self.adopt_drawn_size(window_id, toplevel.window_geometry());
            let is = self.window_manager.get(window_id).map(|w| w.geometry);
            // One that is no larger stays where the user has put it.
            if let (Some(was), Some(is)) = (was, is)
                && (is.width > was.width || is.height > was.height)
            {
                let on = self.output_for_window(was);
                let usable = on.and_then(|on| self.outputs.get(&on)).map(|on| on.usable);
                self.fit_on_output(window_id, usable);
            }
            self.emit_pending();
            return;
        }
        let app_id = toplevel.app_id().unwrap_or_default();
        let title = toplevel.title().unwrap_or_default();
        let pid = toplevel.pid().unwrap_or(0);
        tracing::info!(?id, %app_id, %title, pid, "toplevel mapped");
        self.new_toplevel(key, &app_id, &title, pid);
        // What the client asked for before there was a window to do it to.
        // First of all, while the window's size is still the one it was
        // placed with: that is the one it goes back to. And maximized before
        // fullscreen, which goes back to that in turn.
        let requested = toplevel.requested();
        // It starts like that, also behind the lock: it was configured so.
        let window = self.wayland.window_for(key);
        if let Some(window_id) = window.filter(|_| requested.maximized) {
            self.set_maximized_target(window_id, true);
        }
        if let Some(window_id) = window.filter(|_| requested.fullscreen) {
            self.set_fullscreen_target(window_id, true);
        }
        // The map commit is the client's answer to the initial configure,
        // already acked, and an idle client may not commit again: frame
        // what it mapped with now. The configure `new_toplevel` just
        // scheduled has not gone out yet, so the reframe's size replaces
        // it rather than following it.
        if let Some(window_id) = window {
            self.note_size_limits(window_id, toplevel.state());
            self.adopt_drawn_size(window_id, toplevel.window_geometry());
            self.fit_on_output(window_id, self.usable_geo_for_pointer());
        }
    }

    fn unmapped(&mut self, id: wlr::ToplevelId) {
        // An unmap is not a destroy: the client may map again with the same
        // id. Hide it, and let the model keep the row.
        //
        // Task 14: the model now has its own "unmapped" concept
        // (`Window::mapped`, `WindowManager::set_mapped`) instead of the
        // ledgered gap task 11 documented here -- `is_visible` and
        // `alt_tab_entries` both gate on it, and `focus`/
        // `focus_mru_in_workspace` refuse an unmapped window as a candidate.
        // So an unmap that hits the focused window now really does move
        // focus to the next mapped candidate on the same workspace, the
        // same way `set_minimized_and_reconcile` already does for
        // minimizing the focused window; `window_manager.get(window)` still
        // returns the row (unchanged geometry/title/etc, per `set_mapped`'s
        // own doc), and `is_backed` stays `true` -- only mapped-ness and
        // its consequences on visibility/focus change.
        //
        // The seat trap task 11 closed still matters here too:
        // `sync_focus_change` re-derives keyboard focus from the model
        // (`sync_seat_focus`, at the tail of `sync_window_to_scene` or
        // directly when nothing is focused), so a focused window unmapping
        // with nothing to hand focus to still clears the seat rather than
        // leaving it pointed at a hidden surface.
        tracing::info!(?id, "toplevel unmapped");
        let key = crate::wayland::ToplevelKey::new(id);
        let Some(window) = self.wayland.window_for(key) else {
            return;
        };
        self.wayland.set_visible(window, false);
        let previous = self.focused_id();
        self.window_manager.set_mapped(window, false);
        // Review finding I2: this used to re-pick only when the unmapping
        // window was the *active* workspace's focus, so an unmap on an
        // inactive workspace left that workspace's `focused_window` pointing
        // at the now-unmapped row -- dead to the seat, but still live to
        // `apply_action("close"/"maximize"/"fullscreen"/"snap")` and the
        // decoration actions once the user switched back.
        // `release_focus` resolves the window's *own* workspace, so the
        // active case behaves exactly as before and the inactive case is
        // covered too; when no successor exists it clears the pointer,
        // matching `remove_window`.
        self.window_manager.release_focus(window);
        self.sync_focus_change(previous);
        self.emit_pending();
    }

    fn title_changed(&mut self, toplevel: &wlr::Toplevel<'_>) {
        let id = toplevel.id();
        let key = crate::wayland::ToplevelKey::new(id);
        let title = toplevel.title().unwrap_or_default();
        tracing::info!(?id, %title, "toplevel title changed");
        self.toplevel_title_changed(key, &title);
    }

    fn toplevel_destroyed(&mut self, id: wlr::ToplevelId) {
        // Safe against an id we were never told about (the library documents
        // that this can happen): `forget_toplevel` resolves through the map
        // and returns early on a miss, and never indexes.
        tracing::info!(?id, "toplevel destroyed");
        self.forget_toplevel(crate::wayland::ToplevelKey::new(id));
    }

    fn request_maximize(&mut self, toplevel: &wlr::Toplevel<'_>, maximize: bool) {
        let key = crate::wayland::ToplevelKey::new(toplevel.id());
        if !self.reconcile_maximized(key, maximize) {
            // The model didn't change (unknown toplevel, no output yet, or
            // already at the requested state) -- the dispatch layer answers
            // with a bare configure regardless, so xdg-shell's "every
            // request gets a configure" contract is honored either way.
            // Nothing to do here.
        }
        self.restage_opening(key, toplevel);
    }

    fn request_fullscreen(&mut self, toplevel: &wlr::Toplevel<'_>, fullscreen: bool) {
        let key = crate::wayland::ToplevelKey::new(toplevel.id());
        if !self.reconcile_fullscreen(key, fullscreen) {
            // Same contract as `request_maximize` above: dispatch already
            // answers with a bare configure when the model didn't change.
        }
        self.restage_opening(key, toplevel);
    }

    /// Re-review: gated on the lock in `begin_client_move`, like
    /// `request_activate` and the F1 click-to-focus path. That one runs both
    /// `WindowManager::focus` and `sync_focus_change`, so an
    /// `xdg_toplevel.move` arriving from a background client behind the lock
    /// screen would re-pick who owns the keyboard the instant the session
    /// unlocks -- and start a drag against geometry the user cannot see.
    /// Nothing a hidden client asks for may move focus.
    ///
    /// A2 batch-2 follow-up: proven end to end by
    /// `a_locked_session_refuses_a_client_move_request` (in
    /// `compositor/tests/compat_protocols.rs`), which drives this handler
    /// from a real client holding a real implicit pointer grab. Deleting the
    /// gate there turns it red. The
    /// `client_grab_requests_allowed`-only unit test could not: with no
    /// runtime attached, `begin_client_move` returns at its
    /// `pointer_pressed`/`runtime()`/`window_at_point` guards long before
    /// `focus`, so a unit test cannot tell a refusal from those.
    fn request_move(&mut self, id: wlr::ToplevelId) {
        let key = crate::wayland::ToplevelKey::new(id);
        let Some(window_id) = self.wayland.window_for(key) else {
            return;
        };
        self.begin_client_move(window_id);
    }

    /// A toplevel's commit: frame the window the client actually drew.
    ///
    /// The compositor configures a size, but the client chooses what it
    /// commits: a terminal snaps to its cell grid (foot answers 640 with
    /// 636), a client with a minimum size commits more than asked. A frame
    /// kept at the configured size then overhangs a smaller window (its
    /// title-bar buttons past the content's edge) or is overrun by a larger
    /// one (content under the panel). So once the client has answered the
    /// latest configure, its committed window geometry becomes the frame's
    /// content size, the frame keeping its top-left corner, or after a
    /// resize the edges that this did not move.
    ///
    /// Not while a configure is pending: a commit then still answers an
    /// earlier one, and adopting it would undo the resize or maximize just
    /// asked for. The map commit, which comes before the window is
    /// modelled, is adopted from `mapped`; [`State::adopt_drawn_size`] has
    /// the remaining exceptions.
    fn surface_committed(&mut self, surface: &wlr::Surface<'_>) {
        let Some(toplevel) = wlr::Toplevel::from_surface(surface) else {
            return;
        };
        let key = crate::wayland::ToplevelKey::new(toplevel.id());
        let Some(window_id) = self.wayland.window_for(key) else {
            // Not modelled yet: this is the commit that maps the window,
            // which `mapped` adopts itself once the row exists.
            return;
        };
        self.note_size_limits(window_id, toplevel.state());
        if toplevel.configure_pending() {
            return;
        }
        self.adopt_drawn_size(window_id, toplevel.window_geometry());
    }

    /// Locked-session gate, for the same reason as `Self::request_move`.
    ///
    /// The reason is *nearly* the same: `begin_client_resize` does not
    /// focus, it only starts a `ResizeMachine` grab. What a hidden client
    /// gains without this gate is therefore the geometry, not the keyboard
    /// -- it resizes itself behind the lock screen off pointer motion the
    /// user believes the lock surface is consuming.
    /// `a_locked_session_refuses_a_client_resize_request` asserts exactly
    /// that geometry, since focus would say nothing here.
    fn request_resize(&mut self, id: wlr::ToplevelId, edges: wlr::Edges) {
        let key = crate::wayland::ToplevelKey::new(id);
        let Some(window_id) = self.wayland.window_for(key) else {
            return;
        };
        self.begin_client_resize(window_id, edges);
    }

    /// xdg-decoration negotiation, both halves in one place: record what the
    /// client asked for in the model, then answer with what this compositor
    /// is actually going to do.
    ///
    /// The answer is `decoration::has_ssd`, not an echo of the preference:
    /// that predicate is already the single definition of "do we draw a
    /// title bar for this window" (`sync_window_to_scene`, `content_rect`,
    /// the hit-test), so routing the reply through it is what keeps the
    /// client's belief and the compositor's own drawing from ever
    /// disagreeing. A client asking for client-side decorations gets them
    /// (`is_csd` honors an explicit request); a client asking for
    /// server-side, or stating no preference at all, gets our band.
    ///
    /// A toplevel with no model window yet -- the normal case, since a
    /// decoration is created before the initial commit and `mapped` has not
    /// run -- has its preference parked in `pending_decorations` and is
    /// still answered here, because a request must never be left unanswered
    /// (the dispatch layer would otherwise impose its own blanket
    /// server-side default). Before the initial commit that answer is made
    /// from the preference alone: there is no app-id to read from a bare
    /// `ToplevelId`. It is only provisional, and it is *staged* rather than
    /// sent while the surface is uninitialized, so `initial_commit` -- which
    /// has both the app-id and the parked preference -- overwrites it before
    /// anything reaches the client (review finding L1). After it, `opening`
    /// has the app-id, and the size goes with the answer.
    fn request_decoration_mode(
        &mut self,
        id: wlr::ToplevelId,
        preference: Option<wlr::DecorationMode>,
    ) {
        // `client_decorations_requested` is the model's own spelling of the
        // same three-valued answer: "the client wants to draw them itself",
        // "the client wants the server to", "the client did not say".
        let requested = match preference {
            Some(wlr::DecorationMode::ClientSide) => Some(true),
            Some(wlr::DecorationMode::ServerSide) => Some(false),
            None => None,
        };
        let key = crate::wayland::ToplevelKey::new(id);
        let window = self.wayland.window_for(key);
        let app_id = match window.and_then(|w| self.window_manager.get(w)) {
            Some(w) => w.app_id.clone(),
            None => self
                .opening
                .get(&key)
                .map(|opening| opening.app_id.clone())
                .unwrap_or_default(),
        };
        match window {
            Some(window) => {
                self.window_manager
                    .set_client_decorations_requested(window, requested);
            }
            None => {
                self.pending_decorations.insert(key, requested);
            }
        }

        // Whether it is fullscreen is left out, as in `initial_commit`: nobody
        // draws a title bar then, and the client is not asked again when it no
        // longer is.
        let ssd = crate::decoration::has_ssd(&app_id, requested, false);
        let mode = if ssd {
            wlr::DecorationMode::ServerSide
        } else {
            wlr::DecorationMode::ClientSide
        };
        self.wayland.set_decoration_mode(key, mode);
        // Its first frame has a title bar over it, or none, by this answer.
        if let Some(opening) = self.opening.get(&key) {
            self.stage_opening_size(key, opening);
        }

        // The band may have to appear or vanish, and the client's content
        // rect changes with it. A window that isn't in the model yet has
        // nothing to sync -- its first sync comes with `mapped`.
        if let Some(window) = window {
            self.sync_window_to_scene(window);
            self.emit_pending();
        }
    }

    /// A client created a wlr-layer-shell surface. Resolve its output --
    /// what it asked for (`output_id` via `output_ids`), or the output
    /// under the pointer (which itself falls back to the lowest index) --
    /// and park it under the `NO_OUTPUT` sentinel if neither resolves,
    /// i.e. no output exists yet at all (review finding M5): the surface
    /// is *not* dropped, because `State::resolve_orphaned_layers` re-homes
    /// every `NO_OUTPUT` entry (and configures it) the moment `new_output`
    /// next fires -- dropping it here left a bar launched before the first
    /// output settled waiting forever for a configure that would never
    /// come, even after one did arrive. Always record it and always answer
    /// -- `configure_layer` is a no-op, correctly, on the sentinel, and is
    /// otherwise safe even before this surface's first commit
    /// (`Runtime::configure_layer_surface` stages pre-initial-commit
    /// answers rather than sending them, see its own doc) -- it is
    /// mandatory: nothing else in this crate's dispatch layer answers a
    /// layer surface that no handler ever does.
    fn new_layer_surface(&mut self, surface: &wlr::LayerSurface<'_>) {
        let id = surface.id();
        let client_output = surface
            .output_id()
            .and_then(|oid| self.output_ids.get(&oid).copied());
        let output = client_output.or_else(|| self.output_for_pointer());
        let sequence = self.next_layer_sequence;
        self.next_layer_sequence += 1;
        // H2: bound the client-controlled exclusive zone at capture time --
        // see `clamp_exclusive_zone`'s own doc.
        let exclusive = clamp_exclusive_zone(
            surface.exclusive_zone(),
            output.and_then(|idx| self.outputs.get(&idx)),
        );
        self.layers.insert(
            id,
            LayerEntry {
                output: output.unwrap_or(NO_OUTPUT),
                sequence,
                layer: surface.layer(),
                anchor: surface.anchor(),
                exclusive,
                size: surface.desired_size(),
                // Always `false` here regardless of what the client asked
                // for -- `keyboard_interactive` reads `current`, which is
                // entirely zeroed until this surface's first commit (see
                // that accessor's own doc). `layer_surface_commit` is
                // where the real value lands.
                interactive: false,
                // False until `layer_surface_mapped` (review finding J2):
                // a surface with no buffer yet must not reserve space.
                mapped: false,
                last_configured: None,
                margin: clamp_margin(surface.margin(), output.and_then(|o| self.outputs.get(&o))),
            },
        );
        // The client left the output unset: this crate chose one on its
        // behalf (`client_output.is_none()`, above), so the raw layer
        // surface's own `output` field needs to agree with the model --
        // `set_layer_surface_output` is the 0.20.12 API for that
        // assignment. A no-op, correctly, with no runtime attached (every
        // unit test in this file) or no live output to name yet (`output`
        // is `None`, parked under `NO_OUTPUT`; `resolve_orphaned_layers`
        // picks this back up the moment one exists).
        if client_output.is_none()
            && let (Some(idx), Some(runtime)) = (output, self.wayland.runtime())
            && let Some(output_id) = self.wlr_output_id_for(idx)
        {
            runtime.set_layer_surface_output(id, output_id);
        }
        self.configure_layer(id);
    }

    /// Every commit of an already-announced layer surface: refresh the
    /// entry from the surface's current request (anchors, exclusive zone
    /// and size all commonly change after mapping) and answer again --
    /// `configure_layer` reads the entry it just updated, so a client that
    /// re-anchors gets reconfigured for its new placement, not its old
    /// one. Then re-derive every output's usable area, since this
    /// surface's exclusive zone may have just changed.
    ///
    /// A miss on `self.layers` cannot happen for any id this crate ever
    /// hands a handler -- `new_layer_surface` always inserts an entry now
    /// (see its own doc on the `NO_OUTPUT` sentinel) -- but the `let …
    /// else` stays as the defensive, panic-free answer for an id this
    /// handler was never told about, the same posture every other handler
    /// in this file takes.
    fn layer_surface_commit(&mut self, surface: &wlr::LayerSurface<'_>) {
        let id = surface.id();
        let Some(output_idx) = self.layers.get(&id).map(|e| e.output) else {
            return;
        };
        // H2: bound the client-controlled exclusive zone at capture time --
        // see `clamp_exclusive_zone`'s own doc. Looked up before the
        // `entry` borrow below, since both read `self.outputs`.
        let exclusive =
            clamp_exclusive_zone(surface.exclusive_zone(), self.outputs.get(&output_idx));
        let Some(entry) = self.layers.get_mut(&id) else {
            return;
        };
        entry.layer = surface.layer();
        entry.anchor = surface.anchor();
        entry.exclusive = exclusive;
        entry.size = surface.desired_size();
        entry.margin = clamp_margin(surface.margin(), self.outputs.get(&entry.output));
        let was_interactive = entry.interactive;
        entry.interactive = surface.keyboard_interactive();
        let now_interactive = entry.interactive;
        self.configure_layer(id);
        self.arrange_layers();
        // N9: a surface that only becomes keyboard-interactive *after* it
        // mapped (a menu that opens with no interactivity, then flips it
        // on once the user drives it) never passes through
        // `layer_surface_mapped`'s own take-focus branch, since that only
        // ever runs once, at map time. See `sync_layer_interactive_focus`'s
        // own doc for the take/release rule this drives.
        self.sync_layer_interactive_focus(id, was_interactive, now_interactive);
    }

    /// The layer surface now has a buffer and is on screen: it starts
    /// reserving its exclusive zone (review finding J2 -- `mapped = true`
    /// before `arrange_layers`, which is what makes this a real fold
    /// rather than the guaranteed no-op it used to be). A
    /// keyboard-interactive surface then takes seat keyboard focus --
    /// `focus_layer_keyboard` refuses an unmapped surface (`None` while
    /// unmapped, per its own doc), which is exactly why this waits for
    /// `mapped` rather than acting from `layer_surface_commit`, where
    /// `interactive` first becomes known but the surface may still be
    /// unmapped.
    fn layer_surface_mapped(&mut self, id: wlr::LayerSurfaceId) {
        if let Some(entry) = self.layers.get_mut(&id) {
            entry.mapped = true;
        }
        self.arrange_layers();
        let Some(entry) = self.layers.get(&id) else {
            return;
        };
        if !entry.interactive {
            return;
        }
        // Through the focus helper: an interactive panel taking the keyboard
        // off a composing text input hides its overlay. No runtime (every
        // unit test) returns silently, exactly like the old early return —
        // only a live miss logs.
        let Some(took) = self.focus_new_layer(id) else {
            return;
        };
        if took {
            self.set_layer_focus(id);
        } else {
            // Finding 8, errors: an interactive panel that just mapped and
            // failed to take keyboard focus used to fail silently, leaving
            // no trace of why an auto-hide launcher/locker never got
            // keyboard input.
            tracing::debug!(
                ?id,
                "interactive layer surface mapped but did not take keyboard focus"
            );
        }
    }

    /// The layer surface should no longer be displayed (not a destroy --
    /// see this method's own trait doc; the entry survives so a remap
    /// finds it again). Stops reserving its exclusive zone (review finding
    /// J2 -- `mapped = false` before `arrange_layers`, which is what makes
    /// this call a real fold instead of a no-op: an unmapped panel used to
    /// leave a permanent hole in the workspace until it was destroyed
    /// outright). If it held keyboard focus, hand focus back to whatever
    /// the model says is focused: `sync_seat_focus` re-derives the seat's
    /// keyboard target from `window_manager` rather than leaving it
    /// pointed at a surface that just stopped being shown.
    fn layer_surface_unmapped(&mut self, id: wlr::LayerSurfaceId) {
        if let Some(entry) = self.layers.get_mut(&id) {
            entry.mapped = false;
            // Review finding I1: wlroots resets the surface's `initialized`
            // flag on every unmap (documented in wlr 0.20.11's `layer.rs`;
            // the crate deliberately refuses to synthesize a fallback
            // configure), so a remap needs a *fresh* mandatory configure --
            // but the remap commit recomputes the identical placement, and
            // `configure_layer`'s storm guard would suppress the send
            // against a surviving `last_configured`. The surface would then
            // never become `mapped`, which is the only thing
            // `arrange_layers`' sweep reconfigures, and the client hangs
            // forever: the auto-hide-panel / toggle-launcher sequence.
            // Forgetting the placement here is what makes the next
            // `configure_layer` unconditionally send.
            entry.last_configured = None;
        }
        if self.layer_focus == Some(id) {
            self.layer_focus = None;
            self.sync_seat_focus();
        }
        self.arrange_layers();
    }

    /// The layer surface is gone for good. Same focus hand-back as
    /// `layer_surface_unmapped` (a destroy while mapped and focused is
    /// legal -- a client can drop its surface without ever unmapping it
    /// first), plus removing the entry, which `layer_surface_unmapped`
    /// deliberately does not. Panic-free on an id this handler was never
    /// told about (the trait's own doc: this can happen) -- both the
    /// focus check and `HashMap::remove` are no-ops on a miss.
    fn layer_surface_destroyed(&mut self, id: wlr::LayerSurfaceId) {
        self.forget_popups_of_root(PopupRoot::Layer(id));
        if self.layer_focus == Some(id) {
            self.layer_focus = None;
            self.sync_seat_focus();
        }
        self.layers.remove(&id);
        self.layer_homes.remove(&id);
        self.hidden_bars.remove(&id);
        self.arrange_layers();
    }

    /// A client created a popup. Resolve its host, record it, and place it.
    ///
    /// The configure attempted here is normally a no-op: the popup's surface
    /// is not `initialized` until its first commit, and the library skips the
    /// call rather than tripping wlroots' own assert (contract §1.2). It is
    /// made anyway so that a popup which *is* already initialized -- a
    /// reposition racing a re-announce -- is placed at once rather than a
    /// round trip later. `popup_initial_commit` is what actually lands the
    /// constraint box on the client's first configure.
    fn new_popup(&mut self, popup: &wlr::Popup<'_>) {
        let key = crate::wayland::PopupKey::new(popup.id());
        let Some(host) = self.popup_host_for(popup.parent()) else {
            tracing::debug!(?key, "popup on a parent this compositor does not model");
            return;
        };
        // Contract §11 E19: the crate folds an unrecognised
        // `xdg_positioner_anchor`/`_gravity` into its `None` variant and binds
        // no logging symbol of its own, so this is the first place a malformed
        // positioner becomes an observable compositor decision -- and the only
        // place it can be logged at all. What is recoverable is the whole
        // ruleset the placement about to run is derived from; the raw wire
        // value is *not*, because `PositionerAnchor::from_raw` /
        // `PositionerGravity::from_raw` make an unknown value indistinguishable
        // from a legitimate `NONE` before it ever reaches this crate (see the
        // fix-report deviation this note is paired with). An `anchor: None` or
        // `gravity: None` in this line is therefore "the client sent NONE, or
        // sent something this protocol version does not define" -- which is
        // exactly the pair of cases a reader debugging a mis-placed menu needs
        // to see.
        let rules = popup.positioner_rules();
        tracing::debug!(
            ?key,
            ?host,
            anchor = ?rules.anchor,
            gravity = ?rules.gravity,
            size = ?rules.size,
            anchor_rect = ?rules.anchor_rect,
            reactive = rules.reactive,
            "placing a popup against its client's positioner"
        );
        self.record_popup(key, host, popup.grab_requested());
        self.configure_popup_now(key);
    }

    /// The popup's first commit: unconstrain before the library answers it.
    ///
    /// Deviation D2. xdg-shell requires the compositor to answer a popup's
    /// first commit or it never maps, and the library does that
    /// unconditionally right after this returns (contract §1.7) -- so this is
    /// the one moment at which the compositor's constraint box can reach the
    /// client's *first* configure rather than its second.
    ///
    /// Also where `reconcile_popup_grab` runs: xdg-shell requires `grab` to
    /// precede this commit, so it is the first point at which
    /// `Popup::grab_requested()` is trustworthy (see `record_popup`'s doc).
    fn popup_initial_commit(&mut self, popup: &wlr::Popup<'_>) {
        self.reconcile_popup_grab(popup);
        self.configure_popup_now(crate::wayland::PopupKey::new(popup.id()));
    }

    /// The popup now has a buffer on screen: it starts answering
    /// `popup_at_point`, and its committed geometry is finally readable.
    fn popup_mapped(&mut self, id: wlr::PopupId) {
        let key = crate::wayland::PopupKey::new(id);
        if let Some(entry) = self.popups.get_mut(&key) {
            entry.mapped = true;
        }
        self.refresh_popup_geometry(key);
        let has_grab = self.wayland.popup_has_grab(key);
        if let Some(entry) = self.popups.get_mut(&key) {
            // It can also ask between its first commit and now.
            entry.grabbing |= has_grab;
        }
        if self.wayland.popup_is_grabbing(key) && !has_grab {
            // Denied, for one because the user did nothing in its client, or
            // over already. xdg-shell has the popup dismissed then.
            tracing::debug!(popup = ?key, "dismissing a popup that has no grab any more");
            self.popups_dismissed += self.wayland.dismiss_popup(key);
            return;
        }
        self.sync_popup_focus();
    }

    /// The popup is no longer displayed. Not a destroy -- the entry survives,
    /// mirroring `layer_surface_unmapped`.
    fn popup_unmapped(&mut self, id: wlr::PopupId) {
        if let Some(entry) = self.popups.get_mut(&crate::wayland::PopupKey::new(id)) {
            entry.mapped = false;
            // Its grab ends with that. It can ask for another before it is
            // shown again.
            entry.grabbing = false;
            entry.took_keyboard = false;
        }
        self.restore_focus_after_popups();
        self.sync_popup_focus();
    }

    /// The client sent `xdg_popup.reposition` with a new positioner: re-run
    /// placement against the current constraint box. The library sends
    /// `xdg_popup.repositioned` with the client's token off the configure
    /// this triggers -- the compositor forges nothing.
    fn popup_reposition(&mut self, popup: &wlr::Popup<'_>) {
        let key = crate::wayland::PopupKey::new(popup.id());
        if !self.popups.contains_key(&key) {
            return;
        }
        self.configure_popup_now(key);
        self.refresh_popup_geometry(key);
    }

    /// The popup is gone for good. Panic-free on an id this handler was never
    /// told about -- contract §1.3's caveat, the same posture
    /// `layer_surface_destroyed` takes.
    ///
    /// When this was the last with a grab, focus goes back to the chain's root
    /// (focus rule 3, deviation D3).
    fn popup_destroyed(&mut self, id: wlr::PopupId) {
        let key = crate::wayland::PopupKey::new(id);
        self.forget_popup(key);
        self.restore_focus_after_popups();
        self.sync_popup_focus();
    }

    // --- Xwayland (X11) ------------------------------------------------------
    //
    // M2 — managed-window parity. A *managed* (non-override-redirect) X11
    // window is first-class alongside xdg toplevels: it enters the same
    // `WindowManager` model and is driven through the same
    // `sync_window_to_scene` path, so SSD, focus/activation, interactive and
    // client-initiated move/resize, maximize/fullscreen/minimize, workspaces,
    // snap, cascade, alt-tab and MRU focus all work through one code path. The
    // only Xwayland-specific bookkeeping here is the `XwaylandSurfaceId ->
    // WindowId` side-table (`xwayland_windows`), the reverse of the
    // `wayland::bind_x11` binding the outbound seam dispatches on; the WM logic
    // itself is never re-implemented per surface kind. State is pushed back to
    // the X11 surface through the `wayland` seam's `SurfaceKey::X11` arms
    // (configure to the SSD content rect, activate, set maximized/fullscreen,
    // scene position/visibility/raise). Override-redirect surfaces stay
    // unmanaged (M3); the crate renders them from their own scene node.

    fn xwayland_ready(&mut self, display_name: Option<&str>) {
        tracing::info!(?display_name, "Xwayland ready");
        // The crate has already pointed Xwayland at this runtime's seat by now
        // (so the clipboard/primary/DND bridge is live). `DISPLAY` and the X11
        // cursor hints are published at *boot* (see `publish_xwayland_env`),
        // where the lazy manager has already reserved the display socket and no
        // other thread yet exists — the only work left for `ready`, once the X
        // server is actually running, is the `Xft.dpi` hint (an X property
        // write, not a process-env mutation, so it has no getenv/setenv race).
        self.xwayland_display = display_name.map(str::to_owned);
        if let Some(name) = display_name {
            // Publish the X11 HiDPI hint (`Xft.dpi` in the root
            // `RESOURCE_MANAGER`) so X11 toolkits size for the output scale.
            Self::export_x11_dpi(name.to_owned(), self.primary_output_scale());
        }
    }

    fn xwayland_surface_mapped(&mut self, surface: &wlr::XwaylandSurface<'_>) {
        let sid = surface.id();
        if surface.override_redirect() {
            // Override-redirect pop-ups (menus, tooltips, combo/dropdown lists,
            // drag icons) are unmanaged: placed at their own client coordinates,
            // in the band above managed toplevels, with no SSD, tracked in the
            // OR side-table rather than the `Window` model (M3, Decision 4).
            self.map_override_redirect(surface);
            return;
        }
        if let Some(&window_id) = self.xwayland_windows.get(&sid) {
            // Remapped after an unmap while the row survived (an X11 window can
            // unmap and map again keeping its id). Treat it as a visibility
            // change, matching the xdg `mapped` remap arm.
            self.window_manager.set_mapped(window_id, true);
            self.sync_window_to_scene(window_id);
            self.emit_pending();
            return;
        }
        self.add_managed_x11(surface);
    }

    fn xwayland_surface_unmapped(&mut self, id: wlr::XwaylandSurfaceId) {
        // An X11 unmap removes the model row. Idempotent against an id we do
        // not know (a surface that never mapped, or a double unmap/destroy):
        // the take-or-return guard makes it a no-op. (Parity note: xdg keeps
        // the row on unmap and hides it; X11 windows are removed because a
        // re-map mints a fresh model row, which is simpler and correct for the
        // less common X11 remap case.) The id is *either* a managed window or an
        // OR pop-up, never both, so both removals are tried — each is a no-op on
        // the wrong table. An OR menu's unmap is exactly how it is dismissed.
        self.remove_xwayland_window(id);
        self.remove_override_redirect(id);
    }

    fn xwayland_surface_destroyed(&mut self, id: wlr::XwaylandSurfaceId) {
        // Same removal as unmap, and equally safe against an unknown id (the
        // trait documents that `destroyed` may name one we were never told
        // about).
        self.remove_xwayland_window(id);
        self.remove_override_redirect(id);
    }

    fn xwayland_title_changed(&mut self, surface: &wlr::XwaylandSurface<'_>) {
        let Some(&window_id) = self.xwayland_windows.get(&surface.id()) else {
            return;
        };
        let title = surface.title().unwrap_or_default();
        if self.window_manager.set_title(window_id, title).is_some() {
            self.sync_window_to_scene(window_id);
            self.emit_pending();
        }
    }

    fn xwayland_class_changed(&mut self, surface: &wlr::XwaylandSurface<'_>) {
        let Some(&window_id) = self.xwayland_windows.get(&surface.id()) else {
            return;
        };
        let app_id = surface
            .class()
            .or_else(|| surface.instance())
            .unwrap_or_default();
        // `app_id` drives `decoration::has_ssd`, so a class change can flip a
        // window between decorated and undecorated; resync when it actually
        // changed (`set_app_id` returns `None` on a no-op, and emits nothing —
        // the contract has no `app_id` update field, but a snapshot reads the
        // model fresh).
        if self.window_manager.set_app_id(window_id, app_id).is_some() {
            self.sync_window_to_scene(window_id);
            self.emit_pending();
        }
    }

    fn xwayland_request_configure(&mut self, id: wlr::XwaylandSurfaceId, geometry: wlr::Box2D) {
        // An override-redirect pop-up self-positioning: honour it verbatim —
        // an OR surface owns its own coordinates (a menu that follows its
        // anchor, a tooltip that repositions). Move the scene node to the new
        // client coordinates and keep the side-table's geometry in step, so a
        // later probe/reposition reads the truth. No SSD, no model row.
        if let Some(or) = self.override_redirect.get_mut(&id) {
            or.geometry = Rectangle {
                x: geometry.x,
                y: geometry.y,
                width: geometry.width.max(1),
                height: geometry.height.max(1),
            };
            let (x, y) = (or.geometry.x, or.geometry.y);
            if let Some(rt) = self.wayland.runtime() {
                rt.set_xwayland_surface_position(id, x, y);
            }
            return;
        }
        // A managed X11 client self-positioning/resizing. icedtea is a floating
        // WM, so honour it — but the request is in *content* terms (the client
        // knows nothing of the SSD strip), and the model's geometry is the
        // frame, so add the title bar back on for a decorated window before
        // storing it, then let the shared path re-inset and re-configure. Skip
        // a resize while an interactive grab owns the window, so a client
        // configure cannot fight a drag/resize in progress.
        let Some(&window_id) = self.xwayland_windows.get(&id) else {
            // Not mapped yet. It gets what it asks for, where it asks for it, and
            // is placed when it maps, with the size it then has. Without an answer
            // it would neither have that size nor be told so, and a client that
            // waits for the answer before it maps waits in vain (xterm: 5 s).
            if let Some(rt) = self.wayland.runtime() {
                rt.configure_xwayland_surface(id, geometry);
            }
            return;
        };
        if self.drag.window_id() == Some(window_id) || self.resize.window_id() == Some(window_id) {
            return;
        }
        let Some(w) = self.window_manager.get(window_id) else {
            return;
        };
        let ssd =
            crate::decoration::has_ssd(&w.app_id, w.client_decorations_requested, w.fullscreen);
        // A maximized/fullscreen window's geometry is WM-owned; ignore a
        // client's attempt to move out of it, matching how xdg toplevels are
        // pinned in those states.
        if w.maximized || w.fullscreen {
            return;
        }
        // The client's request is in *content* terms (an X11 window knows
        // nothing of the SSD strip); convert it to a frame the same way
        // `add_managed_x11` does, through the shared `frame_rect` inverse, so
        // the two never disagree by a title bar (review finding #2).
        let content = icedtea_contract::Rectangle {
            x: geometry.x,
            y: geometry.y,
            width: geometry.width,
            height: geometry.height,
        };
        // Clamp so a self-positioning client cannot push its title bar (its only
        // drag handle and window buttons) off the top/edge of the output, the
        // same clamp map-time placement applies (review finding #9).
        let frame = self.clamp_frame_onto_output(crate::decoration::frame_rect(content, ssd));
        if self.window_manager.set_geometry(window_id, frame).is_some() {
            self.sync_window_to_scene(window_id);
            self.emit_pending();
        }
    }

    fn xwayland_request_move(&mut self, id: wlr::XwaylandSurfaceId) {
        // `_NET_WM_MOVERESIZE` move: drive the same interactive grab an xdg
        // `xdg_toplevel.move` does (`begin_client_move` is WindowId-keyed and
        // gates on the pointer being pressed), which writes geometry back
        // through the shared `sync_window_to_scene` path.
        let Some(&window_id) = self.xwayland_windows.get(&id) else {
            return;
        };
        self.begin_client_move(window_id);
    }

    fn xwayland_request_resize(&mut self, id: wlr::XwaylandSurfaceId, edges: wlr::Edges) {
        let Some(&window_id) = self.xwayland_windows.get(&id) else {
            return;
        };
        self.begin_client_resize(window_id, edges);
    }

    fn xwayland_request_maximize(&mut self, id: wlr::XwaylandSurfaceId, maximized: bool) {
        // The same WM state machine xdg `request_maximize` drives — geometry,
        // restore slot and the reflect-back configure all come from
        // `set_maximized_target` -> `sync_window_to_scene`, whose seam pushes
        // `set_xwayland_surface_maximized` back to the client.
        // Behind the lock as in `reconcile_maximized`.
        let Some(&window_id) = self.xwayland_windows.get(&id) else {
            return;
        };
        if maximized && self.session_locked {
            return;
        }
        self.set_maximized_target(window_id, maximized);
    }

    fn xwayland_request_fullscreen(&mut self, id: wlr::XwaylandSurfaceId, fullscreen: bool) {
        let Some(&window_id) = self.xwayland_windows.get(&id) else {
            return;
        };
        if fullscreen && self.session_locked {
            return;
        }
        self.set_fullscreen_target(window_id, fullscreen);
    }

    fn xwayland_request_minimize(&mut self, id: wlr::XwaylandSurfaceId, minimized: bool) {
        let Some(&window_id) = self.xwayland_windows.get(&id) else {
            return;
        };
        // It hands the focus to another window.
        if self.session_locked {
            return;
        }
        self.set_minimized_and_reconcile(window_id, minimized);
    }

    /// An X11 client asked to be activated (`_NET_ACTIVE_WINDOW`).
    ///
    /// Finding F9: this used to run its own, far more permissive policy --
    /// *honor* the request for any mapped, non-minimized window on the
    /// active workspace -- so an X11 client could take the keyboard from
    /// under the user at will, while the very same ask over
    /// `xdg-activation-v1` was refused by `activation_may_steal_focus`.
    /// Two protocols, one behavior: an `_NET_ACTIVE_WINDOW` message carries
    /// no activation token, so it has no seat serial (`has_seat = false`)
    /// and names no requesting toplevel (`requester = None`) -- exactly the
    /// input on which that policy returns `false`. An X11 activate therefore
    /// never steals; it raises the attention hint the shell surfaces
    /// instead, the same fallback `request_activate` uses, so the shell does
    /// not have to care which protocol a window speaks.
    ///
    /// Gated on the lock for the same reason `request_activate` is (finding
    /// F1), and it returns early for a target that already holds focus:
    /// there is nothing to raise and nothing to flag.
    fn xwayland_request_activate(&mut self, id: wlr::XwaylandSurfaceId) {
        if self.session_locked {
            tracing::debug!(
                ?id,
                "ignoring X11 activate request while the session is locked"
            );
            return;
        }
        let Some(&window_id) = self.xwayland_windows.get(&id) else {
            return;
        };
        let focused = self.focused_id();
        if focused == Some(window_id) {
            return;
        }
        let active_workspace = self.window_manager.active_workspace();
        let target_activatable = self
            .window_manager
            .get(window_id)
            .is_some_and(|w| w.mapped && !w.minimized && w.workspace == active_workspace);
        // Written as the real call rather than a hardcoded `false` so the
        // two protocols cannot drift: if the policy ever grows a case a
        // token-less request satisfies, this picks it up for free.
        if activation_may_steal_focus(false, target_activatable, None, focused) {
            if self.window_manager.focus(window_id).is_some() {
                // Explicit toplevel-focus assertion must release any keyboard-
                // interactive layer surface's grab first (review finding #3),
                // exactly as `DbCommand::Focus`, alt-tab and a pointer press do.
                // After the successful `focus`, never before: a focus that did
                // not happen must leave `layer_focus` untouched.
                self.release_layer_focus();
                self.sync_focus_change(focused);
                self.emit_pending();
            }
            return;
        }
        tracing::debug!(
            ?window_id,
            target_activatable,
            "refusing X11 focus steal; flagging attention instead"
        );
        self.raise_attention_if_answerable(window_id);
        self.emit_pending();
    }

    fn xwayland_override_redirect_changed(&mut self, surface: &wlr::XwaylandSurface<'_>) {
        // A live surface can flip its override-redirect flag; the compositor
        // migrates it between the managed `Window` model and the unmanaged OR
        // side-table in both directions, with no leak and no double-track (M3,
        // task 3). The surface handle carries the new flag *and* the identity
        // needed to re-model it on the path it is moving to.
        let sid = surface.id();
        if surface.override_redirect() {
            // managed → OR. Drop the model row first (this also tears down its
            // SSD and reseats focus), then re-add it as an unmanaged pop-up.
            // `map_override_redirect` reparents the still-live scene node up into
            // `Band::Top` and places it at the client's own coordinates.
            // Idempotent if it was somehow already OR: `remove_xwayland_window`
            // no-ops and `map_override_redirect` overwrites the same entry.
            self.remove_xwayland_window(sid);
            self.map_override_redirect(surface);
        } else {
            // OR → managed. Only meaningful if it was actually an OR surface;
            // for anything else (already managed, or unknown) there is nothing
            // to migrate.
            // Whether the surface flipping to managed was the OR keyboard holder
            // (top of the stack) matters below.
            let was_holder = self.menu_with_keyboard() == Some(sid);
            if self.override_redirect.remove(&sid).is_some() {
                // Drop it from the keyboard stack without restoring model focus
                // here — `add_managed_x11` below reseats focus itself, so a
                // `sync_seat_focus` now would only churn.
                self.or_keyboard_stack.retain(|&id| id != sid);
                // Reparent the scene node back down into the toplevel band, then
                // model it through the shared managed path (SSD, window-type
                // placement, focus), exactly like a fresh managed map.
                if let Some(rt) = self.wayland.runtime() {
                    rt.reparent_xwayland_surface_to_band(sid, wlr::Band::Toplevel);
                }
                self.add_managed_x11(surface);
                // If the promoted surface had held the keyboard as a pop-up, it
                // must keep it now that it is a managed toplevel. `add_managed_x11`
                // focuses it in the model, but `sync_seat_focus` prefers a parent
                // menu still on the OR stack, or a layer surface, so the new
                // window would be focused yet keyboard-dead: it comes before them
                // while focused, and they get it back after. When `sid` was *not*
                // the holder, a parent menu legitimately keeps the keyboard and we
                // leave the seat alone.
                if was_holder && let Some(&wid) = self.xwayland_windows.get(&sid) {
                    self.window_over_menus = Some(wid);
                    self.window_manager.focus(wid);
                    self.sync_seat_focus();
                }
            }
        }
    }
}

/// Inputs for placing IME UI: the caret anchor in output coordinates, the
/// output to clamp against, the original surface-local caret rectangle, and
/// whether a real caret existed.
struct AnchorInputs {
    anchor: icedtea_contract::Rectangle,
    output: Option<icedtea_contract::Rectangle>,
    echo: icedtea_contract::Rectangle,
    had_caret: bool,
}

impl State {
    /// Geometry of the lowest-index output — the single "which screen"
    /// fallback shared by the `DbCommand::OutputSize` arm and popup placement
    /// when focus names no window. `None` before any output exists.
    fn lowest_index_output_geometry(&self) -> Option<icedtea_contract::Rectangle> {
        self.outputs
            .keys()
            .min()
            .copied()
            .and_then(|idx| self.outputs.get(&idx))
            .map(|o| o.geometry)
    }

    /// The node of an arbitrary currently-placed IME candidate popup, for the
    /// test-only position/node oracles. At most one popup is placed in
    /// practice; if several ever coexist this picks an unspecified one
    /// (kept in one helper so the two oracle arms cannot disagree on what
    /// "first" means — and if multi-popup ever matters, sort here).
    fn first_input_popup_node(&self) -> Option<wlr::NodeId> {
        self.input_popup_nodes.values().next().copied()
    }

    /// The placement inputs IME UI positions against, read fresh on every
    /// call: the caret anchor translated into output coordinates, the
    /// output to clamp against, and the surface-local caret rectangle
    /// echoed back to the IME. Shared by the candidate popup arms
    /// (`new_popup_surface`, `popup_repositioned`) and the preedit overlay
    /// so the three cannot disagree on what "under the caret" means.
    ///
    /// The cursor rectangle the client commits is in its surface's local
    /// space (text-input-v3), so the anchor is translated into output
    /// coordinates through the focused window's content origin — the same
    /// translation xdg popups get via `root_surface_origin` — and clamped
    /// against the focused window's own output. Either lookup can miss
    /// (focus not on a window at all): then there is no caret to sit under
    /// and no screen to prefer, so fall back to the lowest-index output.
    ///
    /// The echo stays in the text input's surface-local space
    /// (input-method-v2: `text_input_rectangle` is "a rectangle in surface
    /// local coordinates") — NOT the translated output-space anchor, which
    /// is only for scene placement (A6.2 review lesson).
    ///
    /// `had_caret` is `false` exactly when no caret was found (no runtime,
    /// no focused input, or it went stale): the popup arm logs the popup id
    /// for that case, the overlay arm ignores it.
    fn anchor_inputs(&self) -> AnchorInputs {
        let (origin, output) = self.keyboard_surface();
        // The scene knows about shadows around a window or popup, too.
        let origin = self.wayland.keyboard_focus_position().or(origin);
        let origin = origin.unwrap_or((0, 0));
        let output = output
            .and_then(|idx| self.outputs.get(&idx))
            .map(|o| o.geometry)
            .or_else(|| self.lowest_index_output_geometry());

        // Anchor against the focused text input's last-committed cursor
        // rectangle. `None` (no runtime, no focused input, or it went stale)
        // → a zero anchor, which places the popup at the output origin — the
        // best we can do without a caret to sit under.
        let caret = self
            .wayland
            .runtime()
            .and_then(|rt| rt.focused_text_input_cursor_rectangle());
        let had_caret = caret.is_some();
        let anchor = match &caret {
            Some(b) => icedtea_contract::Rectangle {
                x: origin.0.saturating_add(b.x),
                y: origin.1.saturating_add(b.y),
                width: b.width,
                height: b.height,
            },
            None => icedtea_contract::Rectangle {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
        };
        let echo = caret
            .map(|b| icedtea_contract::Rectangle {
                x: b.x,
                y: b.y,
                width: b.width,
                height: b.height,
            })
            .unwrap_or(icedtea_contract::Rectangle {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            });
        AnchorInputs {
            anchor,
            output,
            echo,
            had_caret,
        }
    }

    /// Where the surface with the keyboard is, in output space, and on which
    /// output: a popup, else an interactive layer surface, else the focused
    /// window.
    fn keyboard_surface(&self) -> (Option<(i32, i32)>, Option<u32>) {
        let popup = self
            .grabbing_popups()
            .into_iter()
            .filter_map(|key| self.popups.get(&key))
            .find(|entry| entry.took_keyboard);
        let (root, offset) = if let Some(popup) = popup {
            (popup.root, (popup.geometry.x, popup.geometry.y))
        } else if let Some(id) = self.layer_focus
            && layer_holds_keyboard_focus(self.layer_focus, &self.layers)
        {
            (PopupRoot::Layer(id), (0, 0))
        } else if let Some(id) = self.focused_id() {
            (PopupRoot::Window(id), (0, 0))
        } else {
            return (None, None);
        };
        let origin = self
            .root_surface_origin(root)
            .map(|(x, y)| (x.saturating_add(offset.0), y.saturating_add(offset.1)));
        (origin, Some(self.popup_output_of_root(root)))
    }

    /// The placement inputs an IME candidate popup is positioned against:
    /// [`Self::anchor_inputs`], plus the no-caret debug log.
    ///
    /// `popup` only names the placement in that log: a zero rect echoed to
    /// the IME is otherwise indistinguishable from a real top-left caret
    /// when debugging misplaced popups.
    fn popup_anchor(&self, popup: wlr::InputPopupSurfaceId) -> AnchorInputs {
        let a = self.anchor_inputs();
        if !a.had_caret {
            tracing::debug!(
                ?popup,
                "placing input popup with no focused caret; using origin anchor"
            );
        }
        a
    }

    /// Run `f` — a seat keyboard-focus change — against the runtime, hiding
    /// the preedit overlay when the IME deactivates across the call.
    ///
    /// Client-driven deactivates arrive via
    /// `SeatHandler::input_method_deactivated`; compositor-driven
    /// keyboard-focus changes fire no such hook (the crate has no focus
    /// dispatcher), yet they still deactivate the IME inside wlroots. Every
    /// focus push in this file routes through here so a mid-compose focus
    /// change can never leave a stale overlay behind. Returns `f`'s value
    /// (`None` with no runtime attached, in which case `f` never runs).
    fn change_keyboard_focus<R>(&mut self, f: impl FnOnce(&wlr::Runtime) -> R) -> Option<R> {
        let before = self.wayland.runtime().map(|rt| rt.input_method_active());
        let rt = self.wayland.runtime()?;
        let out = f(rt);
        let after = self.wayland.runtime().map(|rt| rt.input_method_active());
        if before == Some(true) && after != Some(true) {
            self.hide_preedit_overlay();
        }
        Some(out)
    }

    /// Hide the preedit overlay, if shown: destroy its scene node and clear
    /// the record. Idempotent — every hide path calls this blindly, and a
    /// node already gone (or never created, with no runtime) clears cleanly
    /// rather than double-destroying.
    fn hide_preedit_overlay(&mut self) {
        let Some(overlay) = self.preedit_overlay.take() else {
            return;
        };
        if let Some(rt) = self.wayland.runtime() {
            rt.remove_buffer(overlay.node);
        }
    }

    /// Refresh the preedit overlay from the IME's committed generation:
    /// show or update while it carries composing text, hide otherwise.
    /// Called from `SeatHandler::input_method_committed`, which fires at the
    /// end of every IME commit.
    fn refresh_preedit_overlay(&mut self) {
        let Some(rt) = self.wayland.runtime().cloned() else {
            // No scene: nothing can be shown; drop any record rather than
            // report a node that was never created.
            self.preedit_overlay = None;
            return;
        };
        let Some(committed) = rt.committed_ime_state() else {
            self.hide_preedit_overlay();
            return;
        };
        if !crate::ime_overlay::should_show(&committed) {
            self.hide_preedit_overlay();
            return;
        }
        let Some(preedit) = committed.preedit else {
            self.hide_preedit_overlay();
            return;
        };
        self.show_preedit_overlay(&rt, &preedit.text, preedit.cursor_end);
    }

    /// Show (or update, in place) the overlay for `text` with the IME cursor
    /// at `cursor_end`. The anchor and clamp target come from
    /// [`Self::anchor_inputs`] — the same translated caret the candidate
    /// popup uses; the popup's surface-local echo is discarded here.
    ///
    /// Degrades to hidden wherever the scene refuses: no node kept without
    /// pixels (`rasterize_title` shapes to nothing), no record kept without
    /// a placed node.
    fn show_preedit_overlay(&mut self, rt: &wlr::Runtime, text: &str, cursor_end: i32) {
        let a = self.anchor_inputs();
        let anchor = a.anchor;
        let output = a.output;
        self.fonts.get_or_init(|| {
            (
                cosmic_text::FontSystem::new(),
                cosmic_text::SwashCache::new(),
            )
        });
        // Same panic-free spelling as `ensure_title_raster`'s: `get_mut`
        // cannot miss right after `get_or_init`.
        let Some((fonts, swash)) = self.fonts.get_mut() else {
            self.hide_preedit_overlay();
            return;
        };
        let measured = crate::ime_overlay::measure_preedit(fonts, text, cursor_end);
        let at = crate::ime_overlay::layout_overlay(anchor, &measured, output);
        let Some(px) = Self::rasterize_preedit(fonts, swash, text, &at) else {
            self.hide_preedit_overlay();
            return;
        };
        match self.preedit_overlay.take() {
            Some(overlay) => {
                // In place, like the title path: keeps the node's place in
                // the stacking order instead of re-adding it on top.
                if rt
                    .update_buffer(overlay.node, at.width, at.height, &px)
                    .is_none()
                {
                    rt.remove_buffer(overlay.node);
                    self.preedit_overlay = Self::add_overlay_node(rt, &at, &px);
                } else if rt.set_buffer_position(overlay.node, at.x, at.y).is_some() {
                    self.preedit_overlay = Some(crate::ime_overlay::PreeditOverlay {
                        node: overlay.node,
                        position: (at.x, at.y),
                    });
                } else {
                    rt.remove_buffer(overlay.node);
                }
            }
            None => {
                self.preedit_overlay = Self::add_overlay_node(rt, &at, &px);
            }
        }
    }

    /// Rasterize the overlay's pixels for a placed `at`: dark translucent
    /// box, white text, white caret bar at the cursor. `None` when the text
    /// shapes to nothing (whitespace-only preedit, or no font on this
    /// machine with the glyphs) — the caller hides instead of showing an
    /// empty box, the same degradation a title that didn't shape gets.
    fn rasterize_preedit(
        fonts: &mut cosmic_text::FontSystem,
        swash: &mut cosmic_text::SwashCache,
        text: &str,
        at: &crate::ime_overlay::OverlayLayout,
    ) -> Option<Vec<u8>> {
        let mut px = crate::text::rasterize_title(
            fonts,
            swash,
            text,
            at.width,
            at.height,
            crate::ime_overlay::OVERLAY_PAD_X,
            [255, 255, 255, 255],
        )?;
        // Dark translucent backdrop wherever no glyph pixel landed, so the
        // text reads over any app content. Premultiplied: each channel
        // already scaled by the alpha, which is what the scene graph
        // composites.
        const BG: [u8; 4] = [17, 17, 17, 220];
        for p in px.as_chunks_mut::<4>().0 {
            if p[3] == 0 {
                p.copy_from_slice(&BG);
            }
        }
        // Caret bar at the cursor: two pixels wide, inset from the band's
        // top and bottom, clamped into the buffer so a measure/raster
        // disagreement can never panic.
        let caret_x = (crate::ime_overlay::OVERLAY_PAD_X + at.cursor_x)
            .max(0)
            .min(at.width.saturating_sub(1));
        debug_assert!(caret_x >= 0 && caret_x < at.width);
        for y in 4..at.height.saturating_sub(4).max(5) {
            for dx in 0..2 {
                let x = caret_x.saturating_add(dx).min(at.width.saturating_sub(1));
                debug_assert!(x >= 0 && x < at.width && y >= 0 && y < at.height);
                let i = ((y * at.width + x) * 4) as usize;
                debug_assert!(i + 4 <= px.len());
                px[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
        }
        Some(px)
    }

    /// Create the overlay's scene node in the top band and place it. `None`
    /// (leaving nothing recorded) wherever the scene refuses.
    fn add_overlay_node(
        rt: &wlr::Runtime,
        at: &crate::ime_overlay::OverlayLayout,
        px: &[u8],
    ) -> Option<crate::ime_overlay::PreeditOverlay> {
        let node = rt.add_buffer_in_band(wlr::Band::Top, at.width, at.height, px)?;
        if rt.set_buffer_position(node, at.x, at.y).is_none() {
            rt.remove_buffer(node);
            return None;
        }
        Some(crate::ime_overlay::PreeditOverlay {
            node,
            position: (at.x, at.y),
        })
    }
}

impl wlr::SeatHandler for State {
    fn shortcuts_inhibitor_toggled(&mut self, id: wlr::ShortcutsInhibitorId, active: bool) {
        match active {
            true => self.inhibitors.insert(id, self.keyboard_root()),
            false => self.inhibitors.remove(&id),
        };
    }

    fn key(&mut self, event: &wlr::KeyEvent<'_>) -> bool {
        let m = event.modifiers();
        let mods = to_model_modifiers(m.logo(), m.ctrl(), m.alt(), m.shift());

        // Alt-tab's chosen end condition: the session ends when the
        // configured `cycle:alt_tab` binding's modifier is no longer down.
        // See `alt_tab_should_end`'s doc for why this event's own `keysym`,
        // not just its (stale, on a modifier's own release) `mods`, has to
        // be consulted.
        if self.alt_tab.is_active() {
            let watched = self.watched_alt_tab_modifiers();
            if alt_tab_should_end(watched, mods, event.pressed(), event.keysym()) {
                // Emits its own event internally; nothing to flush here.
                self.end_alt_tab();
            }
        }

        // The key that is pressed now, or released, has nothing between it and what was before.
        let tapping = self.tapping.take();

        // Releases are never consumed: a client that is sent a press but not
        // its release believes the key is still held forever.
        if !event.pressed() {
            if tapping == Some(event.keysym()) && self.may_tap() {
                let action = input::match_tap(&self.config.keybindings, event.keysym());
                if let Some(action) = action {
                    self.apply_action(&action);
                    self.emit_pending();
                }
            }
            return false;
        }

        // The keys are the lock screen's, but for the way out of it and for what
        // is bound to something that is safe.
        if self.session_locked {
            return match self.lock_key(mods, event.keysym()) {
                LockKey::Taken => true,
                LockKey::LogOut => {
                    self.quitting = true;
                    true
                }
                LockKey::Pass => self.handle_key_while_locked(mods, event.keysym()),
            };
        }

        // Not a binding, and so not for an inhibitor to have: the pointer is ours meanwhile.
        if event.keysym() == xkbcommon::xkb::keysyms::KEY_Escape && self.cancel_grab() {
            return true;
        }

        // M8: while a shortcuts inhibitor is active the compositor's own
        // bindings are skipped entirely -- every key goes to the focused
        // client, which is what inhibition promises. Polled, not event-gated
        // (see `shortcuts_inhibited`'s doc): the `shortcuts_inhibitor_toggled`
        // arm only ever sees lifecycle birth/destroy. Returning `false`, not
        // `true`: the key is not consumed, it is rerouted -- swallowing it
        // here would starve the very client that asked for it.
        // But for the way out of the session: see `keeps_quit`.
        let action = input::match_action(&self.config.keybindings, mods, event.keysym());
        let is_quit = action.as_deref() == Some("quit");
        if !is_quit && !input::is_a_modifier(event.keysym()) {
            self.quit_was_kept = false;
        }
        if self.shortcuts_inhibited() && (!is_quit || self.keeps_quit()) {
            if let Some(recording) = self.recording.as_mut().filter(|it| it.is_on) {
                let is_shortcut = !input::is_a_modifier(event.keysym())
                    && !mods.difference(input::Modifiers::SHIFT).is_empty();
                recording.has_shortcut |= is_shortcut;
            }
            return false;
        }

        if mods.is_empty() && input::match_tap(&self.config.keybindings, event.keysym()).is_some() {
            // Not before it is released: it may be the first key of a shortcut.
            self.tapping = self.may_tap().then_some(event.keysym());
            return false;
        }

        let consumed = self.handle_key(mods, event.keysym()).is_some();
        // `handle_key` -> `apply_action` mutates the model, and every
        // mutation owes exactly one event; flush here rather than at the
        // next unrelated sync.
        self.emit_pending();
        consumed
    }

    fn pointer_motion(&mut self, x: f64, y: f64, _time_msec: u32) {
        // The model works in integer output-logical coordinates; the library
        // reports scene coordinates, which for the slice's single output at
        // the layout origin are the same space. `as i32` truncates toward
        // zero, which is what a pixel index wants.
        let pointer = (x as i32, y as i32);
        self.pointer_at = Some((x, y));
        self.pointer_location = pointer;
        // M7 shell mirror: every motion is an observed cursor position (see
        // `note_cursor_at` for the visibility half). Positions arrive
        // post-constraint from the crate, so this mirror can never run
        // ahead of the real cursor.
        self.note_cursor_at(pointer);

        // M7 constraint gate (lock): a locked pointer's motion must not
        // drive focus, hover, drag or resize (see
        // `pointer_locked_for_focus`). The crate normally suppresses the
        // event before it could arrive, making this defense-in-depth; the
        // location mirror above still records it, since the crate cursor
        // genuinely is where the event says.
        if self.pointer_locked_for_focus() {
            self.emit_pending();
            return;
        }

        // Finding F12: the hit test is computed exactly once per motion
        // event and handed to `update_ssd_hover` inside
        // `handle_pointer_motion`, which used to run its own second,
        // allocating `window_at_point` on every single pointer motion.
        let there = self.grip_at(x, y).map(|(_, edges)| edges);
        self.show_grip(there);
        // The title bar below an edge has no button to press there.
        let is_on_edge = there.or(self.grip).is_some();
        let over = self.window_at_point(pointer).filter(|_| !is_on_edge);
        self.handle_pointer_motion_with_hit(pointer, over);
        self.emit_pending();
    }

    fn pointer_axis(
        &mut self,
        _x: f64,
        _y: f64,
        _axis: wlr::PointerAxis,
        _delta: f64,
        _delta_discrete: i32,
        _source: wlr::AxisSource,
        _time_msec: u32,
    ) {
        self.tapping = None;
    }

    fn pointer_button(&mut self, x: f64, y: f64, button: u32, pressed: bool, _time_msec: u32) {
        // BTN_LEFT only: every decoration interaction this compositor has is
        // a left-click one, and forwarding the rest to the client unchanged
        // is the correct behaviour for them. Hoisted above `pointer_pressed`
        // below (review: state.rs:2050-2056) -- both need it before the
        // early return this gate gives everything past it.
        const BTN_LEFT: u32 = 0x110;

        // Set before any routing (Deviation 8): `begin_client_move`/
        // `begin_client_resize` gate an interactive move/resize on this, and
        // it must already reflect *this* event by the time anything below
        // reads it -- including a request that arrives interleaved with the
        // button event itself. Gated on `BTN_LEFT` -- the same button the
        // grab/release path below acts on exclusively -- because this is a
        // single scalar, not a per-button set: an ungated assignment means a
        // right/middle release while the left button is still held wrongly
        // clears it (spuriously rejecting a legit move grab), and a lone
        // right-click press wrongly sets it. "Left button held" is the only
        // reading that matches the grab semantics throughout this file.
        // The press of a button while another one is held goes to where that was pressed.
        let is_first = pressed && self.held_buttons.is_empty();
        if pressed {
            self.held_buttons.insert(button);
        } else {
            self.held_buttons.remove(&button);
        }
        if button == BTN_LEFT {
            self.pointer_pressed = pressed;
        }
        self.quit_was_kept = false;
        self.tapping = None;

        // Recorded before the `BTN_LEFT` gate below, not after: this is the
        // same `pointer_location` `pointer_motion` updates, and a
        // button-only event (which carries no position of its own once
        // `handle_pointer` reads it back) must not skip the update just
        // because the button that arrived happens to not be the left one --
        // a right-click at a new position must still leave
        // `pointer_location` correct for whatever left-click/drag comes
        // next.
        let pointer = (x as i32, y as i32);
        self.pointer_at = Some((x, y));
        self.pointer_location = pointer;
        // M7 shell mirror, same as `pointer_motion`'s: a button event
        // observes the cursor too.
        self.note_cursor_at(pointer);
        if is_first && self.is_outside_layers(x, y) {
            self.emit(Event::PressedOutside);
            self.emit_pending();
        }

        if button != BTN_LEFT {
            if !pressed {
                self.update_grip(x, y);
            }
            return;
        }

        if pressed {
            // M7 constraint gate (lock): a locked pointer's clicks belong
            // to the focused client -- they still reach it through the
            // crate -- and must not start model drags or refocus windows.
            if !self.pointer_locked_for_focus() {
                // The model answers "what is under the pointer", not the scene:
                // the scene knows nothing about workspaces or minimization
                // (review finding I1).
                // It does not know of what else is above the windows, though.
                let unmoved = self.focus_at_popup == self.model_focus();
                if let Some((id, edges)) = self.grip_at(x, y) {
                    self.begin_grip_resize(id, edges, pointer);
                } else {
                    match self.press_above_windows(x, y) {
                        Some(Some(id)) => {
                            self.focus_pressed_window(id);
                        }
                        Some(None) => return,
                        None => {
                            let Some(id) = self.window_at_point(pointer) else {
                                return;
                            };
                            self.handle_pointer(PointerEvent::Press { id, pointer });
                        }
                    }
                }
                if unmoved {
                    // Not what a menu that this closes gives the focus to.
                    self.focus_at_popup = self.model_focus();
                }
            }
        } else {
            self.handle_pointer(PointerEvent::Release { pointer });
            self.drop_grip_shield();
            self.update_grip(x, y);
        }
        self.emit_pending();
    }

    /// M7: a touch point went down.
    ///
    /// Notification-only, by crate design: the down already reached the
    /// touch client through the token path before this runs, and the event
    /// is id-only, so no position arrives and the model cannot focus the
    /// touched window here. All that remains for the consumer is marking
    /// the in-flight touch the snapshot (`touch_active`) and the panel
    /// report. (The test-only `InjectTouchDown` arm knows its coordinates
    /// but likewise only refreshes the flag: focusing there would give
    /// test input model side-effects production hardware can never
    /// produce. A position-carrying touch notification is a possible future
    /// wlr gap -- deliberately not worked around here.)
    fn touch_down(&mut self, _id: wlr::TouchId) {
        self.touch_active = true;
        self.quit_was_kept = false;
        self.tapping = None;
    }

    /// A popup's or drag's grab is over: what had to wait for that is due. The
    /// popups' is over from a click outside on, and their client may be slow to
    /// close them: until then they would still get the keys.
    fn grab_ended(&mut self) {
        let nothing_to_do = self.focus_before_popup.is_none() && !self.seat_sync_owed;
        if nothing_to_do || self.runtime_has_explicit_grab() {
            return;
        }
        // Also one that is not on screen yet: its grab began as it asked.
        for entry in self.popups.values_mut() {
            entry.grabbing = false;
            entry.took_keyboard = false;
        }
        self.restore_focus_after_popups();
    }

    /// M7: a touch point went up. Re-derived rather than cleared: other
    /// points may still be down (multi-touch), and only the seat knows.
    /// See `refresh_touch_active` for the no-runtime reading.
    fn touch_up(&mut self, _id: wlr::TouchId) {
        self.refresh_touch_active();
    }

    /// M7: the touch sequence was cancelled wholesale. No id arrives (the
    /// cancel names no single point) and no points survive it, so this
    /// clears unconditionally rather than re-deriving.
    fn touch_cancelled(&mut self) {
        self.touch_active = false;
    }

    /// M7: a pointer gesture began. Notification-only: the full-fidelity
    /// forward (kind, deltas, finger count) already reached gesture clients
    /// through the crate's token path, so the consumer only forwards the
    /// phase to the shell feed. The id is deliberately unread -- an unknown
    /// (deferred, device-gone) id is harmless by construction.
    fn gesture_began(&mut self, _id: wlr::GestureId) {
        self.tapping = None;
        self.emit(Event::GestureBegan);
        self.emit_pending();
    }

    /// M7: the in-flight gesture ended (completed or cancelled -- both end
    /// the gesture as far as this notification goes). Same terms as
    /// `gesture_began`.
    fn gesture_ended(&mut self, _id: wlr::GestureId) {
        self.emit(Event::GestureEnded);
        self.emit_pending();
    }

    /// M7: a switch toggled.
    ///
    /// The hardware signal names no device and no type, so the reading
    /// comes from the runtime aggregate, which the crate recorded *before*
    /// emitting (record-then-emit). Reading the aggregate rather than the
    /// event's own `on` keeps the emitted signal self-consistent with what
    /// `switch_state()` reports right now -- at the cost that a deferred
    /// delivery of an older toggle reports the latest transition instead;
    /// rapid double-toggles converge on the true final state either way.
    /// Without a runtime -- impossible in production (a toggle implies a
    /// live seat), reachable only in unit tests -- there is nothing
    /// truthful to report, so this stays silent rather than guess a type.
    fn switch_toggled(&mut self, _id: wlr::SwitchId, _on: bool) {
        let Some(rt) = self.wayland.runtime() else {
            tracing::debug!("switch toggled with no runtime attached; ignoring");
            return;
        };
        let Some(state) = rt.switch_state() else {
            tracing::debug!("switch toggled with no switch state recorded; ignoring");
            return;
        };
        self.apply_switch_toggle(state.switch_type, state.on);
    }

    /// A tablet tool did something (M8): notification only, currently
    /// unforwarded. The id is opaque -- the crate exposes no per-tool state
    /// readers -- and client delivery would require driving
    /// `wlr_send_tablet_v2_*`, for which no safe wrapper exists yet (see
    /// the crate's `emit_tablet_tool_event`: wlroots forwards nothing
    /// itself). So this logs at debug and emits nothing for now;
    /// tablet-aware clients do NOT yet receive tool traffic -- only cursor
    /// motion, which arrives because the crate attaches every input device
    /// to the cursor. A dangling id is harmless by construction (see
    /// `tablet_notifications_without_a_runtime_emit_nothing`).
    fn tablet_tool_event(&mut self, _id: wlr::TabletToolId) {
        tracing::debug!("tablet tool notification with no per-tool state to read; ignoring");
    }

    /// A tablet pad did something -- button, ring or strip (M8): same terms
    /// as [`SeatHandler::tablet_tool_event`]. Pad feedback flows through the
    /// pad's grabs only when driven by the compositor, and no safe wrapper
    /// exists yet either -- so, like tool traffic, pad traffic does NOT yet
    /// reach tablet-aware clients. The pad id names hardware this model
    /// never addresses, so this logs at debug and emits nothing, and a
    /// dangling id is harmless by construction.
    fn tablet_pad_event(&mut self, _id: wlr::TabletPadId) {
        tracing::debug!("tablet pad notification with no per-pad state to read; ignoring");
    }

    fn session_lock_requested(&mut self, request: &wlr::SessionLockRequest) -> bool {
        let asker = crate::lock::Asker::of(request);
        let may = self.may_lock(asker);
        if !may {
            tracing::warn!(pid = ?request.pid(), ?asker, "refusing to let a client lock");
        }
        may
    }

    fn session_lock_presented(&mut self, presented: bool) {
        if presented {
            self.lock_presented();
        }
    }

    /// Track `wlr::Runtime::is_session_locked` locally so this model stops
    /// fighting the crate's own focus refusal while locked (see
    /// `session_locked`'s doc on the struct field). On `locked = true`,
    /// normal layout/focus reconciliation is suspended from here on --
    /// `sync_window_to_scene`/`sync_seat_focus` both early-return. On
    /// `locked = false` (a genuine unlock; the crate never calls this with
    /// `false` after a locker dies without unlocking -- that is the
    /// stay-locked security invariant), clear the flag and push the
    /// model's current focus (the MRU/last toplevel; nothing here can have
    /// changed it while locked, since the crate refused it) back out to
    /// the seat and scene in one go.
    fn session_lock_changed(&mut self, locked: bool) {
        if locked {
            self.enter_lock();
            self.boot_lock_arrived();
            self.end_alt_tab();
        } else {
            self.leave_lock();
        }
        self.session_locked = locked;
        self.tapping = None;
        self.grip = None;
        self.drop_grip_shield();
        if locked {
            // Not told again if another locker takes over.
            let runtime = self.wayland.runtime();
            if runtime.is_some_and(|rt| rt.session_lock_is_presented()) {
                self.lock_presented();
            }
        } else {
            self.emit(Event::SessionLockChanged(false));
        }
        // Findings F5/F15, still needed after `wlr` 0.20.26: the crate drops
        // a named shape on a pointer-*focus* change, and a lock engaging (or
        // releasing) under a stationary pointer is not one -- no pointer
        // event happens, so no `focus_change` fires. Without this a client's
        // `Text` cursor rides onto the lock screen, and the lock surface's
        // own I-beam rides back onto the desktop.
        self.apply_cursor_shape(wlr::CursorShape::Default);
        if !locked {
            // Every window, not only the focused one: whatever changed about
            // any of them meanwhile (a title, an icon) was not shown.
            self.sync_scene();
        }
        // Same emit-then-flush pattern as `gesture_began`/`apply_switch_toggle`:
        // `emit` only queues, so the signal reaches `dbus_tx` (and the shell)
        // only once `emit_pending` drains it.
        self.emit_pending();
    }

    /// A client asked, via `cursor-shape-v1`, to name the seat cursor.
    /// wlroots does not apply this itself (see the crate's own
    /// `request_set_shape` doc), so this handler is what makes the request
    /// do anything.
    ///
    /// `TabletTool` requests are ignored (logged at debug): a stray
    /// background tablet-tool client should not repaint the shared cursor
    /// image ahead of whatever the pointer is doing.
    ///
    /// `Pointer` requests are honored unconditionally. Since `wlr` 0.20.26
    /// the crate delivers this callback *only* for the seat client that
    /// currently holds pointer focus, so the surfaceless background daemon
    /// this compositor used to guess at with a model hit test cannot reach
    /// here at all. That includes the locked case: while locked the lock
    /// surface is what holds pointer focus, so its own request (an I-beam in
    /// its password field) arrives and is honored, and nothing else's is.
    ///
    /// **The SSD title bar is the non-obvious consequence of that gate.**
    /// This compositor's server-side decoration is a scene *rect* node
    /// (`render::draw_frame`), not a `wl_surface` — the client's surface
    /// begins `TITLE_BAR_HEIGHT` lower, at `decoration::content_rect`. So
    /// while the pointer sits anywhere on the band, wlroots' pointer focus
    /// is NULL rather than the window's client: the client is sent
    /// `wl_pointer.leave` on the way in, the crate's own
    /// `on_pointer_focus_change` resets the named shape to the default, and
    /// any `set_shape` that client makes from then on is dropped by the
    /// crate before it reaches this handler. That is the correct outcome and
    /// not a gap to work around — a window's client has no business naming
    /// the cursor for a strip *the compositor* draws and owns the hit
    /// testing for (`decoration::hit_test`) — but it does mean "my
    /// `set_shape` did nothing" is expected whenever the pointer is over a
    /// title bar, and it is why the cursor over the band is whatever this
    /// compositor last applied rather than whatever the window asked for.
    ///
    /// Nothing else this compositor puts on screen behaves that way: xdg
    /// popups and layer surfaces are real `wl_surface`s, take pointer focus
    /// normally, and so route their own `set_shape` here like any toplevel.
    /// See `State::popup_at_point` and the popup handlers below for the model
    /// side of that.
    /// `the_ssd_title_bar_drops_a_cursor_shape_request` (in
    /// `compositor/tests/compat_protocols.rs`) pins all three readings.
    fn request_set_shape(
        &mut self,
        device: wlr::CursorShapeDevice,
        serial: u32,
        shape: wlr::CursorShape,
    ) {
        if !Self::honors_cursor_shape_device(device) {
            tracing::debug!(
                ?device,
                serial,
                ?shape,
                "ignoring cursor-shape request from a non-pointer device"
            );
            return;
        }
        self.apply_cursor_shape(shape);
    }

    /// A client asked, via `xdg-activation-v1`, that a surface be focused.
    ///
    /// The decision itself is `activation_may_steal_focus` (see its doc for
    /// why those are the two conditions); this only maps ids and applies the
    /// outcome:
    ///
    /// - honored -> the ordinary explicit-focus path, the same one
    ///   `DbCommand::Focus`, click-to-focus and `xwayland_request_activate`
    ///   take: `WindowManager::focus` (which emits), `release_layer_focus`
    ///   after it succeeds, then `sync_focus_change`. The raise comes free
    ///   with that -- `sync_window_to_scene` raises the focused window when
    ///   `behavior.raise_on_focus` is set -- so there is no new focus or
    ///   stacking machinery here.
    /// - refused -> `set_attention(target, true)`, a shell-facing hint the
    ///   next focus clears. A target that is *already* focused gets neither:
    ///   there is nothing to raise and nothing to flag.
    ///
    /// The honored branch also requires an *activatable* target -- mapped,
    /// not minimized, on the active workspace -- because this compositor
    /// will not switch workspaces or unminimize on a client's say-so.
    /// A request aimed anywhere else is refused (and so flagged), rather
    /// than honored into a no-op.
    fn request_activate(&mut self, target: Option<wlr::ToplevelId>, token: wlr::ActivationToken) {
        // Finding F1 (security): while the session is locked this handler
        // does nothing at all -- neither branch. Honoring one would let a
        // background client move the model's focus behind the lock screen
        // and so choose who receives the keyboard the instant it is
        // released; even the refused branch would raise an attention hint
        // the user cannot see, act on, or clear until then. The same
        // early-return `sync_window_to_scene`/`sync_seat_focus` take.
        if self.session_locked {
            tracing::debug!(
                ?target,
                ?token,
                "ignoring activation request while the session is locked"
            );
            return;
        }
        let Some(target) = target else {
            tracing::debug!(
                ?token,
                "ignoring activation request for a surface with no toplevel"
            );
            return;
        };
        let Some(target_window) = self
            .wayland
            .window_for(crate::wayland::ToplevelKey::new(target))
        else {
            tracing::debug!(
                ?target,
                ?token,
                "ignoring activation request for an untracked toplevel"
            );
            return;
        };
        let focused = self.focused_id();
        if focused == Some(target_window) {
            return;
        }
        let requester = token.requesting_toplevel.and_then(|id| {
            self.wayland
                .window_for(crate::wayland::ToplevelKey::new(id))
        });
        // Owner ruling: a client's activation request never switches
        // workspaces and never unminimizes. Honoring one aimed at a target
        // the focus could not actually land on where the user is looking
        // would be a silent no-op; those fall through to the attention
        // branch, which is exactly the signal the shell wants for them.
        let active_workspace = self.window_manager.active_workspace();
        let target_activatable = self
            .window_manager
            .get(target_window)
            .is_some_and(|w| w.mapped && !w.minimized && w.workspace == active_workspace);
        if activation_may_steal_focus(token.has_seat, target_activatable, requester, focused) {
            tracing::debug!(
                ?target_window,
                ?requester,
                "honoring xdg-activation focus request"
            );
            if self.window_manager.focus(target_window).is_some() {
                // Same ordering as every other explicit focus assertion: only
                // after `focus` actually succeeded, so a refused focus leaves
                // a layer surface's keyboard grab alone.
                self.release_layer_focus();
                self.sync_focus_change(focused);
            }
        } else {
            tracing::debug!(
                ?target_window,
                ?requester,
                has_seat = token.has_seat,
                target_activatable,
                "refusing xdg-activation focus steal; flagging attention instead"
            );
            self.raise_attention_if_answerable(target_window);
        }
        self.emit_pending();
    }

    fn new_popup_surface(&mut self, popup: wlr::InputPopupSurfaceId) {
        // Placement needs the runtime (for the scene node + the anchor rect);
        // no runtime means no scene, so there is nothing to place.
        let Some(rt) = self.wayland.runtime() else {
            return;
        };
        // Create the popup's scene node in the top band. `None` if the popup is
        // already gone or has no surface yet — cases where placing nothing is
        // correct — or while a scene walk is live. The walk refusal is
        // believed unreachable from single-threaded event dispatch (this
        // signal fires from client request handling, never inside a
        // compositor scene walk), so there is no retry: a refused popup is
        // dropped, and logged.
        let Some(node) = rt.add_input_popup_in_band(popup, wlr::Band::Top) else {
            tracing::debug!(?popup, "input popup placement refused; dropping");
            return;
        };

        // Anchor + output + surface-local echo, shared with the reposition arm
        // (see `State::popup_anchor`).
        let a = self.popup_anchor(popup);
        let anchor = a.anchor;
        let output = a.output;
        let echo = a.echo;

        // The popup's own committed size is not known at creation (the IME has
        // not necessarily attached a buffer yet — `input_popup_size` reads
        // (0, 0) before the first commit). Place against a zero size: the
        // below-the-cursor anchor and origin clamp still apply; right/bottom
        // clamping only matters once a real size is known, which arrives with
        // the reposition event (`popup_repositioned`).
        let popup_size = icedtea_contract::Rectangle {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        };
        let (x, y) = crate::input_method::place_below_clamped(anchor, popup_size, output);

        if rt.set_node_position(node, x, y).is_none() {
            // The node went stale between creation two lines above and this
            // call (a teardown racing placement on the same thread): its
            // position was never applied, so neither record it nor tell the
            // IME it was placed against the anchor.
            tracing::debug!(
                ?popup,
                "popup scene node went stale before positioning; dropping placement"
            );
            return;
        }
        // Record the placed node so the test-only InputPopupPosition oracle can
        // read its scene position back (the crate has no by-id accessor).
        self.input_popup_nodes.insert(popup, node);
        // Tell the popup which rectangle it was anchored against
        // (surface-local — see `State::popup_anchor` for why the echo is not
        // the translated anchor).
        let anchor_box = wlr::Box2D::new(echo.x, echo.y, echo.width, echo.height);
        rt.send_input_popup_rectangle(popup, anchor_box);
    }

    fn popup_repositioned(&mut self, popup: wlr::InputPopupSurfaceId) {
        // Re-placement needs the runtime (for the node move + the fresh
        // anchor); no runtime means no scene, so there is nothing to move.
        // Known limitation: the crate only emits this when a popup is
        // tracked, so a caret commit with no popup re-anchors nothing;
        // the overlay then stays stale until the next IME commit. A future
        // wlr version should emit ungated when the IME is active.
        let Some(rt) = self.wayland.runtime() else {
            return;
        };
        // Same translated-anchor computation as creation: the caret moved
        // under the live popup, so re-read the anchor (plus the output and
        // the surface-local echo) fresh rather than reusing the
        // creation-time position.
        let a = self.popup_anchor(popup);
        let anchor = a.anchor;
        let output = a.output;
        let echo = a.echo;
        // The popup's own extent, now that it may have committed a buffer.
        // Unknown id, destroyed popup, or no surface yet → (0, 0): the same
        // zero-size placement creation uses, harmless for a popup whose node
        // lookup below then misses anyway.
        let size = rt.input_popup_size(popup).unwrap_or((0, 0));
        let popup_rect = icedtea_contract::Rectangle {
            x: 0,
            y: 0,
            width: size.0,
            height: size.1,
        };
        let (x, y) = crate::input_method::place_below_clamped(anchor, popup_rect, output);
        // The record is untouched: the node was tracked at creation, and a
        // popup destroyed while this event was queued already cleared it via
        // `popup_surface_destroyed` — an unknown id is a silent no-op.
        let Some(node) = self.input_popup_nodes.get(&popup).copied() else {
            tracing::debug!(
                ?popup,
                "input popup reposition for untracked popup; dropping"
            );
            return;
        };
        if rt.set_node_position(node, x, y).is_none() {
            tracing::debug!(
                ?popup,
                "popup scene node went stale before repositioning; dropping"
            );
            return;
        }
        // Re-tell the popup its (possibly moved) rectangle, surface-local —
        // never the translated anchor (see `State::popup_anchor`).
        let anchor_box = wlr::Box2D::new(echo.x, echo.y, echo.width, echo.height);
        rt.send_input_popup_rectangle(popup, anchor_box);

        // Keep the preedit overlay glued to the caret: a caret commit
        // without an IME commit moves the popup via this hook but not the
        // overlay via `input_method_committed`, so refresh it here while
        // it is shown.
        if self.preedit_overlay.is_some() {
            self.refresh_preedit_overlay();
        }
    }

    fn popup_surface_destroyed(&mut self, popup: wlr::InputPopupSurfaceId) {
        // Drop the compositor's record of the placed node. The crate itself
        // tears down the popup's scene node on destroy (FIX-A10-NODE); this only
        // clears our by-id lookup so the InputPopupPosition oracle stops
        // reporting a gone popup.
        self.input_popup_nodes.remove(&popup);
    }

    /// The bound IME committed: the relay to the focused text input already
    /// went out, so this only refreshes the preedit overlay from the fresh
    /// committed generation — show/update while it carries composing text,
    /// hide on commit-string, delete, or preedit-clear.
    fn input_method_committed(&mut self) {
        self.refresh_preedit_overlay();
    }

    /// The bound IME deactivated (client-driven: text-input disable or
    /// destroy, IME destroy, session lock/unlock — never a keyboard-focus
    /// change, whose hide path is `change_keyboard_focus`): whatever was
    /// composing is gone, so the overlay goes with it, unconditionally.
    fn input_method_deactivated(&mut self) {
        self.hide_preedit_overlay();
    }
}

#[cfg(test)]
type InLoop = Box<dyn FnOnce(&mut State)>;

/// Run `then` on a compositor that has announced this many headless outputs, and
/// `before` when it is about to.
#[cfg(test)]
pub(crate) fn with_headless_outputs(
    outputs: u32,
    before: impl FnOnce(&mut State),
    then: impl FnOnce(&mut State, &wlr::Runtime) + 'static,
) {
    static ENVIRONMENT: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let guard = ENVIRONMENT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let runtime_dir = tempfile::tempdir().expect("tempdir");
    // SAFETY: whoever else sets these in a test does so with the lock held.
    unsafe {
        std::env::set_var("WLR_BACKENDS", "headless");
        std::env::set_var("WLR_RENDERER", "pixman");
        std::env::set_var("WLR_HEADLESS_OUTPUTS", outputs.to_string());
        std::env::set_var("XDG_RUNTIME_DIR", runtime_dir.path());
    }
    let display = wlr::Display::new().expect("display");
    let backend = wlr::Backend::autocreate(&display.event_loop()).expect("backend");
    let runtime = wlr::Runtime::new().expect("runtime");
    runtime.init_graphics(&display, &backend).expect("graphics");
    runtime.create_xdg_shell(&display, 6).expect("xdg_wm_base");
    runtime.create_seat(&display, "seat0").expect("seat0");
    drop(guard);
    let (tx, _rx) = crossbeam_channel::unbounded();
    let mut state = State::new(icedtea_registry_schema::default_config(), tx);
    state.wayland.attach(runtime.clone());
    before(&mut state);
    let within = runtime.clone();
    state.in_loop = Some(Box::new(move |state| then(state, &within)));
    backend
        .run_all(&display, &mut state, &runtime, wlr::Until::Turns(3))
        .expect("run_all");
    assert!(state.in_loop.is_none(), "it was not run");
}

#[cfg(test)]
mod tests {
    use super::*;
    use icedtea_contract::Rectangle;
    use icedtea_registry_schema::default_config;

    const DEFAULT_GEO: Rectangle = Rectangle {
        x: 0,
        y: 0,
        width: 640,
        height: 400,
    };

    #[test]
    fn state_emits_pending_events_on_channel() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.window_manager.add_window("app", "t", 1, DEFAULT_GEO);
        state.emit_pending();
        assert!(matches!(
            rx.try_recv().map(|e| e.event),
            Ok(Event::WindowOpened(_))
        ));
    }

    #[test]
    fn decoration_action_for_returns_close_on_button_click() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let id = state.window_manager.add_window("app", "t", 1, DEFAULT_GEO);
        state
            .window_manager
            .set_geometry(
                id,
                Rectangle {
                    x: 100,
                    y: 100,
                    width: 600,
                    height: 400,
                },
            )
            .unwrap();
        state.window_manager.focus(id).unwrap();
        let geo = Rectangle {
            x: 100,
            y: 100,
            width: 600,
            height: 400,
        };
        // Click on rightmost button (close button)
        let close_pt = (geo.x + geo.width - 5, geo.y + 5);
        assert_eq!(
            state.decoration_action_for(id, close_pt),
            Some(crate::decoration::DecorationAction::Close)
        );
    }

    #[test]
    fn decoration_action_for_returns_none_for_unfocused_window() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let id1 = state
            .window_manager
            .add_window("app1", "t1", 1, DEFAULT_GEO);
        let _id2 = state
            .window_manager
            .add_window("app2", "t2", 2, DEFAULT_GEO);
        // _id2 is now focused; id1 is unfocused
        state
            .window_manager
            .set_geometry(
                id1,
                Rectangle {
                    x: 100,
                    y: 100,
                    width: 600,
                    height: 400,
                },
            )
            .unwrap();
        let geo = Rectangle {
            x: 100,
            y: 100,
            width: 600,
            height: 400,
        };
        let close_pt = (geo.x + geo.width - 5, geo.y + 5);
        // Should return None because id1 is not focused
        assert_eq!(state.decoration_action_for(id1, close_pt), None);
    }

    #[test]
    fn decoration_action_for_returns_none_for_fullscreen_window() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.outputs.insert(
            0,
            OutputSurface::new(Rectangle {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            }),
        );
        let id = state.window_manager.add_window("app", "t", 1, DEFAULT_GEO);
        state.window_manager.focus(id).unwrap();
        state.toggle_fullscreen(id).unwrap();
        let geo = Rectangle {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let close_pt = (geo.x + 5, geo.y + 5);
        // Should return None because window is fullscreen
        assert_eq!(state.decoration_action_for(id, close_pt), None);
    }

    #[test]
    fn decoration_action_for_ignores_csd_and_still_returns_close() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let id = state
            .window_manager
            .add_window("org.gtk.App", "t", 1, DEFAULT_GEO);
        state
            .window_manager
            .set_geometry(
                id,
                Rectangle {
                    x: 100,
                    y: 100,
                    width: 600,
                    height: 400,
                },
            )
            .unwrap();
        state.window_manager.focus(id).unwrap();
        state
            .window_manager
            .set_client_decorations_requested(id, Some(true))
            .unwrap();
        let geo = Rectangle {
            x: 100,
            y: 100,
            width: 600,
            height: 400,
        };
        let close_pt = (geo.x + geo.width - 5, geo.y + 5);
        // Should work even though client requested decorations (decoration_action_for doesn't filter by CSD)
        // CSD filtering happens at rendering time in draw_frame
        assert_eq!(
            state.decoration_action_for(id, close_pt),
            Some(crate::decoration::DecorationAction::Close)
        );
    }

    #[test]
    fn toggle_fullscreen_flips_state_and_geometry() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.outputs.insert(
            0,
            OutputSurface::new(Rectangle {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            }),
        );
        let id = state.window_manager.add_window("app", "t", 1, DEFAULT_GEO);
        state.toggle_fullscreen(id).unwrap();
        let w = state.window_manager.get(id).unwrap();
        assert!(w.fullscreen);
        assert_eq!(
            w.geometry,
            Rectangle {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080
            }
        );
    }

    // NOTE (brief deviation): the brief's Step-1 sample for
    // `apply_action_switches_workspaces_and_snaps` calls
    // `state.window_manager.add_window("app", "t", 1)` (3 args), never
    // registers an output, and adds the window *before* switching
    // workspaces. Three real bugs, not just transcription noise:
    //   1. 3-arg `add_window` no longer compiles against the new 5-arg
    //      signature (this task's own change).
    //   2. `snap()` reads `self.outputs` (empty by default in `State::new`)
    //      to find output geometry, despite the brief's own prose saying
    //      "the tests assume ... a 1000x800 output" -- nothing in the
    //      sample ever inserts one.
    //   3. `WindowManager::focused_window()` is scoped to the *active*
    //      workspace (established well before this task -- see
    //      `window.rs`'s `move_to_workspace_keeps_focus_valid` test, which
    //      asserts exactly this). Adding the window on workspace 0 and then
    //      switching to workspace 2 (index 1) leaves workspace 1 with no
    //      focused window at all, so `apply_action("snap:left")` -- which
    //      dispatches through `focused_window()` -- would return `None`
    //      and the `.unwrap()` would panic. Switching workspace *first*,
    //      then adding the window (which auto-focuses on whatever is
    //      currently active), keeps the window's workspace and the active
    //      workspace in agreement, matching how a real "switch to an empty
    //      workspace, open something there, then snap it" sequence would
    //      actually behave.
    // All three are fixed below; the assertions are unchanged from the
    // brief.
    #[test]
    fn apply_action_switches_workspaces_and_snaps() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.outputs.insert(
            0,
            OutputSurface::new(Rectangle {
                x: 0,
                y: 0,
                width: 1000,
                height: 800,
            }),
        );
        state.apply_action("workspace:2").unwrap();
        assert_eq!(state.window_manager.active_workspace(), 1);
        let id = state.window_manager.add_window("app", "t", 1, DEFAULT_GEO);
        state.apply_action("snap:left").unwrap();
        assert_eq!(
            state.window_manager.get(id).unwrap().geometry.width,
            1000 / 2 - 16
        );
        state.apply_action("snap:restore").unwrap();
        assert_eq!(state.window_manager.get(id).unwrap().geometry.width, 640);
    }

    // Review: field codes must be stripped (not exec'd literally) and `%%`
    // unescaped, mirroring the shell's `display_exec` rule -- minus the
    // whitespace collapsing, which would corrupt quoted multi-space args.
    #[test]
    fn strip_exec_field_codes_mirrors_the_display_rule() {
        // Every code token is dropped but its separators stay (no
        // whitespace collapsing here): 13 codes between single spaces
        // leave 14 spaces.
        assert_eq!(
            strip_exec_field_codes("foo %f %F %u %U %d %D %n %N %i %c %k %v %m bar"),
            format!("foo{}bar", " ".repeat(14))
        );
        assert_eq!(strip_exec_field_codes("foo%fbar"), "foobar");
        assert_eq!(strip_exec_field_codes("100%% done"), "100% done");
        assert_eq!(strip_exec_field_codes("foo %%f bar"), "foo %f bar");
        assert_eq!(
            strip_exec_field_codes("run %d %Q 50% off"),
            "run  %Q 50% off"
        );
        // No whitespace collapsing: quoted multi-space args survive intact
        // for `parse_spawn_argv`.
        assert_eq!(strip_exec_field_codes("foo \"a  b\" %f"), "foo \"a  b\" ");
    }

    /// What `text` parses to when its program needs no terminal.
    fn plain(exec: &str) -> Option<LaunchEntry> {
        Some(LaunchEntry {
            exec: exec.to_string(),
            terminal: false,
        })
    }

    // Mutation check: drop the `terminal` branch of `launch_argv`, join its
    // words into one, or take a blank setting as it is, and the argv differs.
    #[test]
    fn a_terminal_app_is_handed_to_the_terminal_word_by_word() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let entry = LaunchEntry {
            exec: "vim \"a b\" $HOME;x".into(),
            terminal: true,
        };
        let argv = |state: &State| {
            let (program, args) = state.launch_argv(&entry)?;
            Some([vec![program], args].concat())
        };
        assert_eq!(argv(&state).unwrap(), ["foot", "vim", "a b", "$HOME;x"]);
        state.config.behavior.terminal = "'/opt/my term' -e".into();
        assert_eq!(
            argv(&state).unwrap(),
            ["/opt/my term", "-e", "vim", "a b", "$HOME;x"]
        );
        for blank in ["", " ", "''"] {
            state.config.behavior.terminal = blank.into();
            assert_eq!(argv(&state).unwrap(), ["foot", "vim", "a b", "$HOME;x"]);
        }
    }

    /// Super+Return opens the configured terminal, from the binding every
    /// installed config has already; any other command is what it says.
    // Mutation check: hand `terminal` to `parse_spawn_argv` as it is, or keep
    // the trailing `-e`, and an assertion fails.
    #[test]
    fn the_terminal_binding_opens_the_configured_terminal() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let binding = &state.config.keybindings["spawn:terminal"];
        assert_eq!(binding.key, "KEY_Return");
        let mut opens = |setting: &str, command: &str| {
            state.config.behavior.terminal = setting.into();
            let (program, args) = state.spawn_argv(command)?;
            Some([vec![program], args].concat().join("|"))
        };
        let mut terminal = |setting| opens(setting, "terminal");
        assert_eq!(terminal("foot").as_deref(), Some("foot"));
        assert_eq!(terminal("alacritty -e").as_deref(), Some("alacritty"));
        assert_eq!(
            terminal("'/opt/my term' --title x --").as_deref(),
            Some("/opt/my term|--title|x")
        );
        for blank in ["", " ", "''"] {
            assert_eq!(terminal(blank).as_deref(), Some("foot"), "the default");
        }
        assert_eq!(opens("foot", "kitty -e").as_deref(), Some("kitty|-e"));
        assert_eq!(opens("foot", "terminal x").as_deref(), Some("terminal|x"));
    }

    // Mutation check: call `parse_spawn_argv` in `apply_action`'s `"spawn"`
    // arm again and nothing is written.
    #[test]
    fn the_terminal_action_runs_it() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker");
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.config.behavior.terminal = format!("mkdir '{}'", marker.display());
        assert_eq!(state.apply_action("spawn:terminal"), Some(()));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !marker.exists() {
            assert!(std::time::Instant::now() < deadline, "it did not run");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    // Review: overlong ids can never resolve (`NAME_MAX`) and are rejected
    // before any filesystem touch.
    #[test]
    fn lookup_app_exec_rejects_overlong_app_ids() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("ok.desktop"),
            "[Desktop Entry]\nName=O\nExec=ok\n",
        )
        .unwrap();
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.set_app_dirs(vec![dir.path().to_path_buf()]);
        assert_eq!(state.lookup_app_exec("ok"), plain("ok"));
        assert_eq!(state.lookup_app_exec(&"a".repeat(256)), None);
    }

    // Review finding (HIGH, lex-review testing): every test above drives
    // `parse_spawn_argv` directly, so a revert of the `"spawn"` arm in
    // `apply_action` back to `Command::new("sh").arg("-c").arg(cmd)` (the
    // exact regression `parse_spawn_argv_does_not_expand_shell_metacharacters`
    // means to guard against) would leave all of them green -- none of them
    // ever calls `apply_action` at all. This test drives the real
    // `apply_action("spawn:...")` wiring end-to-end and asserts an
    // observable difference between a direct argv exec and a shell exec: the
    // spawned program (a tiny shell script acting purely as a probe -- it is
    // never invoked as a shell by `apply_action` itself) records its raw
    // `$@` to a marker file. A command string containing `$HOME` is
    // dispatched through `apply_action`; if `apply_action` execs directly
    // (the fix), the probe receives the two literal characters `$HOME` as
    // its argv, unexpanded. If `apply_action` reverted to `sh -c`, the outer
    // shell would expand `$HOME` to the real home directory *before* the
    // probe ever saw it, so the marker would contain a real path instead of
    // the literal string -- a safe (non-destructive), reliably observable
    // stand-in for the metacharacter-injection risk the fix closes.
    #[test]
    fn apply_action_spawn_execs_directly_without_shell_expansion() {
        let dir = tempfile::tempdir().unwrap();
        let probe_path = dir.path().join("probe.sh");
        let marker_path = dir.path().join("marker.txt");
        std::fs::write(
            &probe_path,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$1\".out\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&probe_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let action = format!(
            "spawn:{} {} $HOME",
            probe_path.display(),
            marker_path.display()
        );
        assert_eq!(state.apply_action(&action), Some(()));

        let out_path = format!("{}.out", marker_path.display());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut contents = None;
        while std::time::Instant::now() < deadline {
            // The shell creates the file before the probe writes to it.
            if let Ok(s) = std::fs::read_to_string(&out_path)
                && s.lines().count() >= 2
            {
                contents = Some(s);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let contents = contents.expect("probe script must run and write its marker");
        let lines: Vec<&str> = contents.lines().collect();
        // argv[0] (the probe's own $1) is the marker path itself, echoed
        // back as the first word of "$@"; argv[1] must be the literal,
        // unexpanded `$HOME` -- a shell-exec revert would put a real
        // filesystem path (or empty string) there instead.
        assert_eq!(lines.last().copied(), Some("$HOME"));
    }

    #[test]
    fn apply_config_reconciles_workspace_names_without_dropping_windows() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        // default_config has 4 workspaces; the window stays on workspace 0.
        let a = state.window_manager.add_window("a", "a", 1, DEFAULT_GEO);
        let mut cfg = icedtea_registry_schema::default_config();
        cfg.workspace_names = vec!["A".into(), "B".into()];
        let events = state.apply_config(cfg);

        // Workspace list reconciled in place to the new names/count.
        let info = state.window_manager.workspace_info();
        assert_eq!(info.len(), 2);
        assert_eq!(info[0].name, "A");
        assert_eq!(info[1].name, "B");
        assert!(events.iter().any(|e| matches!(e, Event::WorkspaceList(_))));

        // The window on a still-existing workspace index survives with its
        // assignment intact -- and no WindowClosed was emitted for it.
        assert!(
            state.window_manager.get(a).is_some(),
            "window survives a reload"
        );
        assert_eq!(state.window_manager.get(a).unwrap().workspace, 0);
        assert!(!events.iter().any(|e| matches!(e, Event::WindowClosed(_))));
    }

    /// A reload that removes the workspace a window sits on migrates that
    /// window to workspace 0 rather than dropping it (the decided semantics
    /// of `WindowManager::set_workspace_names`). Workspace 0 is also the
    /// (untouched, default) active workspace here, so `apply_config`'s M-1
    /// belt-and-braces re-pick (mirroring review finding I6) legitimately
    /// picks the migrated window back up as `focused_window` -- it is now
    /// the sole candidate sitting on the active workspace, exactly the
    /// "migrated window must not be left with a dangling focus pointer"
    /// case the fix exists for.
    #[test]
    fn apply_config_migrates_windows_off_removed_workspaces_to_zero() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        // default_config has 4 workspaces; park the window on workspace 2.
        let a = state.window_manager.add_window("a", "a", 1, DEFAULT_GEO);
        state.window_manager.set_workspace(a, 2).unwrap();
        assert_eq!(state.window_manager.get(a).unwrap().workspace, 2);

        let mut cfg = icedtea_registry_schema::default_config();
        cfg.workspace_names = vec!["only".into()]; // removes workspaces 1..4
        let events = state.apply_config(cfg);

        let w = state
            .window_manager
            .get(a)
            .expect("window survives, is not closed");
        assert_eq!(
            w.workspace, 0,
            "a window on a removed workspace migrates to 0"
        );
        assert!(
            w.focused,
            "M-1: landing on the active workspace with no focus set must re-pick it"
        );
        assert!(!events.iter().any(|e| matches!(e, Event::WindowClosed(_))));
    }

    /// M1 (review): truncating the workspace list below the active index must
    /// clamp `active_workspace` back to 0 AND emit exactly one
    /// `WorkspaceSet{active: true}` -- `WorkspaceList` does not carry the
    /// active index, so subscribers would otherwise keep showing the vanished
    /// workspace until a manual switch.
    #[test]
    fn apply_config_emits_workspace_set_when_active_workspace_is_truncated() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        // default_config has 4 workspaces; make workspace 3 active.
        assert!(state.window_manager.set_active_workspace(3));
        assert_eq!(state.window_manager.active_workspace(), 3);
        // Drain setup events so we only observe the reload's.
        state.window_manager.pending_events.clear();

        let mut cfg = icedtea_registry_schema::default_config();
        cfg.workspace_names = vec!["only".into()]; // removes workspaces 1..4
        let _ = state.apply_config(cfg);

        assert_eq!(
            state.window_manager.active_workspace(),
            0,
            "active clamps into range"
        );
        assert!(
            state
                .window_manager
                .pending_events
                .iter()
                .any(|se| matches!(
                    se.event,
                    Event::WorkspaceSet {
                        id: 0,
                        active: true
                    }
                )),
            "clamping the active workspace must emit a WorkspaceSet"
        );
    }

    /// M-1 (review): truncating the workspace list out from under the
    /// *active* workspace migrates its window to workspace 0 (clearing that
    /// window's own `focused` flag, matching `set_workspace_names`'
    /// documented per-window behavior) but must not leave `focused_window()`
    /// empty -- `apply_config` has to re-pick a successor on the (now-active)
    /// workspace 0, the same belt-and-braces guard `forget_window` already
    /// applies (review finding I6) and `switch_workspace` already applies.
    /// Without that re-pick, the next close/maximize/snap hotkey silently
    /// no-ops on a dangling focus pointer until the user clicks or switches
    /// workspace.
    #[test]
    fn apply_config_refocuses_migrated_window_when_active_workspace_is_truncated() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        // default_config has 4 workspaces; park the window on workspace 2
        // and make that workspace active and the window focused.
        let a = state.window_manager.add_window("a", "a", 1, DEFAULT_GEO);
        state.window_manager.set_workspace(a, 2).unwrap();
        assert!(state.window_manager.set_active_workspace(2));
        state.window_manager.focus(a).unwrap();
        assert_eq!(state.window_manager.focused_window().map(|w| w.id), Some(a));

        let mut cfg = icedtea_registry_schema::default_config();
        cfg.workspace_names = vec!["only".into()]; // removes workspaces 1..4
        let _ = state.apply_config(cfg);

        // The window migrated to workspace 0, which is now also the active
        // (clamped) workspace, and it must be the one thing `focused_window`
        // reports -- not `None`.
        assert_eq!(state.window_manager.active_workspace(), 0);
        assert_eq!(state.window_manager.get(a).unwrap().workspace, 0);
        let focused = state.window_manager.focused_window();
        assert_eq!(
            focused.map(|w| w.id),
            Some(a),
            "a migrated window must be re-focused, not left with a dangling focus pointer"
        );
        assert!(
            focused.unwrap().focused,
            "the re-picked window's own focused flag must be set"
        );
    }

    /// Review finding: the brief's own sample test for this name is vacuous
    /// in a plain unit-test harness -- `sync_window_to_scene` early-returns
    /// on `!is_backed(id)`, and nothing in the sample binds the window to a
    /// toplevel, so `apply_reloaded_config`'s recolor/resync block is a
    /// guaranteed no-op regardless of whether it exists (confirmed by
    /// deleting that block and rerunning: the sample still passed).
    ///
    /// This version closes that gap the way the harness actually allows:
    /// `wayland::ToplevelKey::for_test` + `Wayland::bind` make the window
    /// `is_backed` without needing a real `wlr::Runtime` (only the
    /// scene-graph painting inside `sync_ssd` needs one -- see its own
    /// `let Some(runtime) = ... else { return }` guard -- but
    /// `ensure_title_raster` runs *before* that guard, so the raster cache,
    /// this crate's palette-keyed memo, still gets driven for a backed
    /// window even in a runtime-less unit test). Seeding a cached raster
    /// under the *old* palette and asserting its pixels differ after a
    /// reload with a *new* palette is a genuine regression guard: deleting
    /// `apply_reloaded_config`'s `self.sync_scene()` call (which is what
    /// reaches `sync_window_to_scene` -> `ensure_title_raster` for every
    /// surviving window) leaves the pre-reload pixels in place and fails
    /// this test.
    #[test]
    fn reload_rethemes_surviving_windows_and_recolors_background() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        // "app" is not GTK-style, so `decoration::has_ssd` gives it a
        // server-side title bar -- `sync_window_to_scene` only rasterizes a
        // title for a decorated, visible window.
        let id = state.window_manager.add_window(
            "app",
            "t",
            1,
            Rectangle {
                x: 0,
                y: 0,
                width: 300,
                height: 200,
            },
        );
        state
            .wayland
            .bind(id, crate::wayland::ToplevelKey::for_test(1));

        // Drive one sync under the *old* palette to seed the cache, then
        // capture its pixels.
        state.sync_scene();
        let before = state
            .title_rasters
            .get(&id)
            .expect("a decorated, backed window must have a cached title raster")
            .pixels
            .clone();

        let mut cfg = icedtea_registry_schema::default_config();
        cfg.appearance.palette.background = "#abcdef".into();
        cfg.appearance.palette.foreground = "#123456".into();
        state.apply_reloaded_config(cfg);

        assert!(state.window_manager.get(id).is_some(), "window survived");
        assert_eq!(state.config.appearance.palette.background, "#abcdef");
        let after = state
            .title_rasters
            .get(&id)
            .expect("the raster survives the reload (Task 4 preserve contract)")
            .pixels
            .clone();
        assert_ne!(
            before, after,
            "a reload with a new foreground must have re-driven sync_window_to_scene, \
             re-rasterizing the title against the new palette-resolved color"
        );
    }

    #[test]
    fn reload_reswaps_wallpaper_only_on_path_change() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state
            .wallpaper
            .set_decoded(Some(image::RgbaImage::from_pixel(
                1,
                1,
                image::Rgba([0, 0, 0, 255]),
            )));
        let mut cfg = icedtea_registry_schema::default_config();
        cfg.appearance.wallpaper = Some("/nonexistent/x.png".into());
        state.apply_reloaded_config(cfg);
        assert!(
            state.wallpaper.decoded().is_none(),
            "path change clears the stale wallpaper before redecode"
        );
    }

    /// The negative counterpart the review flagged as missing: reloading
    /// with the *same* wallpaper path (including the default `None`) must
    /// leave the already-decoded image in place rather than clearing it and
    /// re-spawning a decode for nothing.
    #[test]
    fn reload_leaves_wallpaper_untouched_when_the_path_is_unchanged() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        let img = image::RgbaImage::from_pixel(1, 1, image::Rgba([7, 7, 7, 255]));
        state.wallpaper.set_decoded(Some(img.clone()));

        // Same wallpaper path as `default_config()` (`None`), only an
        // unrelated field changes.
        let mut cfg = icedtea_registry_schema::default_config();
        cfg.appearance.palette.background = "#abcdef".into();
        assert_eq!(
            cfg.appearance.wallpaper, state.config.appearance.wallpaper,
            "path unchanged"
        );
        state.apply_reloaded_config(cfg);

        assert_eq!(
            state.wallpaper.decoded(),
            Some(&img),
            "an unchanged wallpaper path must not clear the already-decoded image"
        );
    }

    #[test]
    fn close_action_removes_focused() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let id = state.window_manager.add_window("app", "t", 1, DEFAULT_GEO);
        state.apply_action("close").unwrap();
        assert!(state.window_manager.get(id).is_none());
    }

    #[test]
    fn alt_tab_cycles_focus() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let a = state.window_manager.add_window("a", "a", 1, DEFAULT_GEO);
        let b = state.window_manager.add_window("b", "b", 2, DEFAULT_GEO);
        state.apply_action("cycle:alt_tab").unwrap();
        assert!(state.window_manager.get(a).unwrap().focused);
        state.apply_action("cycle:alt_tab").unwrap();
        assert!(state.window_manager.get(b).unwrap().focused);
        state.apply_action("cycle:alt_tab").unwrap();
        assert!(state.window_manager.get(a).unwrap().focused);
    }

    /// Where nothing has the focus, the window used last is the one to go to. What is
    /// opened while the keys are held was used after all others, and what is closed is
    /// not brought back. A reload that ends it all does as the keys do.
    // Mutation checks: always step at the start; put the entries at the front of the
    // order; keep one that is gone; do not settle the order at a reload.
    #[test]
    fn cycling_settles_the_order_of_use() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let mut add = |app: &str| state.window_manager.add_window(app, app, 1, DEFAULT_GEO);
        let (a, b, c, d) = (add("a"), add("b"), add("c"), add("d"));
        let order = |state: &State| state.window_manager.alt_tab_entries();
        let cycle = |state: &mut State| state.apply_action("cycle:alt_tab").unwrap();

        cycle(&mut state);
        cycle(&mut state);
        assert_eq!(state.focused_id(), Some(b));
        state.window_manager.remove_window(c);
        state.end_alt_tab();
        assert_eq!(order(&state), [b, d, a]);

        cycle(&mut state);
        assert_eq!(state.focused_id(), Some(d));
        cycle(&mut state);
        assert_eq!(state.focused_id(), Some(a));
        let e = state.window_manager.add_window("e", "e", 1, DEFAULT_GEO);
        state.end_alt_tab();
        assert_eq!(order(&state), [e, b, d, a]);

        cycle(&mut state);
        cycle(&mut state);
        assert_eq!(state.focused_id(), Some(d));
        let mut cfg = default_config();
        cfg.keybindings.clear();
        state.apply_config(cfg);
        assert_eq!(order(&state), [d, e, b, a]);

        for id in [d, e, b, a] {
            state.window_manager.set_minimized(id, true).unwrap();
        }
        state.window_manager.refocus_after_hide(0);
        assert_eq!(state.focused_id(), None);
        state.window_manager.set_minimized(b, false).unwrap();
        state.window_manager.set_minimized(a, false).unwrap();
        assert_eq!(state.focused_id(), None);
        cycle(&mut state);
        assert_eq!(state.focused_id(), Some(b));
    }

    #[test]
    fn handle_key_dispatches_bound_action() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let id = state.window_manager.add_window("app", "t", 1, DEFAULT_GEO);
        // Default config binds SUPER+q to "close" (see registry-schema/src/lib.rs).
        state
            .handle_key(input::Modifiers::SUPER, input::key_name_to_keysym("KEY_q"))
            .unwrap();
        assert!(state.window_manager.get(id).is_none());
    }

    #[test]
    fn handle_key_ignores_unbound_combo() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        assert_eq!(state.handle_key(input::Modifiers::empty(), 0x12345), None);
    }

    #[test]
    fn handle_pointer_drag_moves_window_without_snap() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.outputs.insert(
            0,
            OutputSurface::new(Rectangle {
                x: 0,
                y: 0,
                width: 1000,
                height: 800,
            }),
        );
        let id = state.window_manager.add_window(
            "app",
            "t",
            1,
            Rectangle {
                x: 100,
                y: 100,
                width: 640,
                height: 400,
            },
        );
        state.window_manager.focus(id).unwrap();
        // Press inside the title bar's move area (not on a button).
        state
            .handle_pointer(PointerEvent::Press {
                id,
                pointer: (120, 105),
            })
            .unwrap();
        // Drag to a point away from any snap edge.
        state
            .handle_pointer(PointerEvent::Motion {
                pointer: (400, 400),
            })
            .unwrap();
        assert_eq!(state.snap_preview, None);
        // Where its button to close it is by the model, which has yet to hear of the move.
        let pointer = (735, 105);
        let geo = state.window_manager.get(id).unwrap().geometry;
        assert!(crate::decoration::button_at(geo, pointer).is_some());
        state
            .handle_pointer(PointerEvent::Motion { pointer })
            .unwrap();
        assert_eq!(state.ssd_hover, None);
        state
            .handle_pointer(PointerEvent::Release {
                pointer: (400, 400),
            })
            .unwrap();
        let geo = state.window_manager.get(id).unwrap().geometry;
        // grab_offset was (20, 5); released at (400, 400) => top-left (380, 395).
        assert_eq!((geo.x, geo.y), (380, 395));
    }

    #[test]
    fn handle_pointer_drag_to_edge_snaps() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.outputs.insert(
            0,
            OutputSurface::new(Rectangle {
                x: 0,
                y: 0,
                width: 1000,
                height: 800,
            }),
        );
        let id = state.window_manager.add_window(
            "app",
            "t",
            1,
            Rectangle {
                x: 100,
                y: 100,
                width: 640,
                height: 400,
            },
        );
        state.window_manager.focus(id).unwrap();
        state
            .handle_pointer(PointerEvent::Press {
                id,
                pointer: (120, 105),
            })
            .unwrap();
        state
            .handle_pointer(PointerEvent::Motion { pointer: (2, 400) })
            .unwrap();
        assert!(state.snap_preview.is_some());
        state
            .handle_pointer(PointerEvent::Release { pointer: (2, 400) })
            .unwrap();
        let geo = state.window_manager.get(id).unwrap().geometry;
        assert_eq!(geo.width, 1000 / 2 - 16);
        assert_eq!(state.snap_preview, None);
    }

    /// Whatever else decides where a window is, or whether it is there, ends the drag or the
    /// resize of it, and has the last word. All else leaves them be.
    // Mutation checks: ask it only when a window is synced, or only when one is closed; put the
    // window back where it was before; leave out any of what is held; hold the window as it was before a step of the resize or before its
    // client drew it; leave the preview.
    #[test]
    fn a_grab_ends_when_something_else_places_its_window() {
        use wlr::ToplevelHandler as _;
        type Change = fn(&mut State, WindowId, WindowId);
        let ends: [(&str, Change); 14] = [
            ("fullscreen", |state, id, _| {
                state.set_fullscreen_target(id, true).unwrap();
            }),
            ("maximized", |state, id, _| {
                state.set_maximized_target(id, true).unwrap();
            }),
            // It is where it was, by chance.
            ("fullscreen in place", |state, id, _| {
                state.window_manager.set_fullscreen(id, true).unwrap();
                state.sync_window_to_scene(id);
            }),
            ("maximized in place", |state, id, _| {
                state.window_manager.set_maximized(id, true).unwrap();
                state.sync_window_to_scene(id);
            }),
            ("snapped in place", |state, id, _| {
                let geometry = state.window_manager.get(id).unwrap().geometry;
                let snapped = Some(SnapZone::Left);
                state.floating.insert(id, Floating { geometry, snapped });
                state.sync_window_to_scene(id);
            }),
            ("snapped", |state, id, _| {
                state.snap(id, SnapZone::Right).unwrap();
            }),
            ("minimized", |state, id, _| {
                state.set_minimized_and_reconcile(id, true).unwrap();
            }),
            ("taken along to another workspace", |state, id, _| {
                state.move_to_workspace(id, 1).unwrap();
            }),
            ("left on its workspace", |state, _, _| {
                state.switch_workspace(1).unwrap();
            }),
            ("unmapped", |state, _, _| {
                state.unmapped(wlr::ToplevelId::dangling_nth_for_test(1));
            }),
            ("unmapped behind another", |state, _, other| {
                state.handle_command(crate::dbus::DbCommand::Focus(other));
                state.unmapped(wlr::ToplevelId::dangling_nth_for_test(1));
            }),
            ("placed", |state, id, _| {
                let geometry = state.window_manager.get(id).unwrap().geometry;
                let x = geometry.x + 1;
                let geometry = Rectangle { x, ..geometry };
                state.window_manager.set_geometry(id, geometry).unwrap();
                state.sync_window_to_scene(id);
            }),
            ("closed", |state, _, _| {
                state.forget_toplevel(crate::wayland::ToplevelKey::for_test(1));
            }),
            ("closed as the last one", |state, _, _| {
                state.forget_toplevel(crate::wayland::ToplevelKey::for_test(2));
                state.forget_toplevel(crate::wayland::ToplevelKey::for_test(1));
            }),
        ];
        let stays: [(&str, Change); 4] = [
            ("nothing", |_, _, _| {}),
            ("the focus", |state, _, other| {
                state.handle_command(crate::dbus::DbCommand::Focus(other));
            }),
            ("another window", |state, _, other| {
                state.set_maximized_target(other, true).unwrap();
            }),
            ("all synced", |state, _, _| state.sync_scene()),
        ];
        let cases = ends.iter().map(|case| (case, true));
        for ((name, change), is_over) in cases.chain(stays.iter().map(|case| (case, false))) {
            for resizes in [false, true] {
                let case = format!("{name}, resizes: {resizes}");
                let (mut state, _rx) = state_with_output(1000, 800);
                let key = crate::wayland::ToplevelKey::for_test(1);
                state.new_toplevel(crate::wayland::ToplevelKey::for_test(2), "b", "B", 1);
                state.new_toplevel(key, "a", "A", 1);
                let id = state.wayland.window_for(key).unwrap();
                let other = crate::wayland::ToplevelKey::for_test(2);
                let other = state.wayland.window_for(other).unwrap();
                let geometry = Rectangle {
                    x: 100,
                    y: 100,
                    width: 400,
                    height: 300,
                };
                state.window_manager.set_geometry(id, geometry).unwrap();
                let press = (120, 105);
                state.handle_pointer(PointerEvent::Press { id, pointer: press });
                assert_eq!(state.drag.window_id(), Some(id), "{case}");
                if resizes {
                    state.drag.cancel();
                    let edges = input::ResizeEdges {
                        right: true,
                        ..Default::default()
                    };
                    state.resize.begin(id, edges, geometry, press);
                }
                // Its client draws it smaller than it was told, which is not heeded in a resize.
                let drawn = wlr::Box2D {
                    x: 0,
                    y: 0,
                    width: 300,
                    height: 200,
                };
                state.adopt_drawn_size(id, drawn);
                for pointer in [(300, 300), (2, 400)] {
                    state.handle_pointer(PointerEvent::Motion { pointer });
                }
                assert_eq!(state.snap_preview.is_some(), !resizes, "{case}: control");

                let before = state.window_manager.get(id).unwrap().geometry;
                change(&mut state, id, other);
                if *name == "placed" {
                    let x = before.x + 1;
                    let geometry = state.window_manager.get(id).unwrap().geometry;
                    assert_eq!(geometry, Rectangle { x, ..before }, "{case}");
                }
                assert_eq!(state.snap_preview.is_none(), is_over || resizes, "{case}");
                let grabbed = state.drag.window_id().or(state.resize.window_id());
                assert_eq!(grabbed, (!is_over).then_some(id), "{case}");
                let placed = state.window_manager.get(id).cloned();
                if let Some(w) = placed.as_ref().filter(|_| is_over) {
                    assert_eq!(state.shown_geometry(w), w.geometry, "{case}");
                }
                for pointer in [(310, 300), (320, 310)] {
                    state.handle_pointer(PointerEvent::Motion { pointer });
                }
                let pointer = (330, 320);
                state.handle_pointer(PointerEvent::Release { pointer });
                let now = state.window_manager.get(id).cloned();
                let geometry = |w: Option<&crate::window::Window>| w.map(|w| w.geometry);
                let has_moved = geometry(now.as_ref()) != geometry(placed.as_ref());
                assert_eq!(has_moved, !is_over, "{case}");
                assert_eq!(state.snap_preview, None, "{case}");
            }
        }
    }

    /// A drag or a resize that is cancelled leaves the window as it was, and the release of the
    /// button does nothing.
    // Mutation checks: leave the size, or the place on the screen, or the preview; go on with
    // the grab; say that there was one each time.
    #[test]
    fn a_cancelled_grab_leaves_the_window_as_it_was() {
        for resizes in [false, true] {
            let (mut state, _rx) = state_with_output(1000, 800);
            let key = crate::wayland::ToplevelKey::for_test(1);
            state.new_toplevel(key, "a", "A", 1);
            let id = state.wayland.window_for(key).unwrap();
            let before = state.window_manager.get(id).unwrap().geometry;
            let pointer = (before.x + 20, before.y + 5);
            assert!(!state.cancel_grab());
            if resizes {
                let edges = input::ResizeEdges {
                    left: true,
                    ..Default::default()
                };
                state.resize.begin(id, edges, before, pointer);
            } else {
                state.handle_pointer(PointerEvent::Press { id, pointer });
            }
            for pointer in [(400, 300), (2, 400)] {
                state.handle_pointer(PointerEvent::Motion { pointer });
            }
            let shown = |state: &State| {
                let w = state.window_manager.get(id).unwrap();
                (state.shown_geometry(w), w.geometry)
            };
            assert_ne!(shown(&state).0, before, "control");
            assert_eq!(state.snap_preview.is_some(), !resizes, "control");
            assert!(state.cancel_grab());
            assert_eq!(shown(&state), (before, before));
            assert_eq!(state.snap_preview, None);
            let pointer = (2, 400);
            state.handle_pointer(PointerEvent::Release { pointer });
            assert_eq!(shown(&state), (before, before));
            assert!(!state.cancel_grab());
        }
    }

    /// A maximized or snapped window that is dragged gets the size back from before, with the
    /// pointer at the same part of its title bar, and goes along from there. A click leaves it
    /// as it is, and so does a drag that is cancelled.
    // Mutation checks: loosen it at once, or never; keep the size, or the pointer's distance to
    // its left edge; keep it maximized or snapped; take the drag for ended by that; restore less
    // than all when it is cancelled; go by the last drag then.
    #[test]
    fn a_window_that_is_dragged_off_its_place_floats_again() {
        type Place = fn(&mut State, WindowId);
        let places: [(&str, Place); 3] = [
            ("maximized", |state, id| {
                state.set_maximized_target(id, true).unwrap();
            }),
            ("snapped", |state, id| {
                state.snap(id, SnapZone::Right).unwrap();
            }),
            ("both", |state, id| {
                state.snap(id, SnapZone::Right).unwrap();
                state.set_maximized_target(id, true).unwrap();
            }),
        ];
        for (name, place) in places {
            let (mut state, _rx) = state_with_output(1000, 800);
            let key = crate::wayland::ToplevelKey::for_test(1);
            state.new_toplevel(key, "a", "A", 1);
            let id = state.wayland.window_for(key).unwrap();
            let floating = Rectangle {
                x: 100,
                y: 100,
                width: 300,
                height: 200,
            };
            state.window_manager.set_geometry(id, floating).unwrap();
            place(&mut state, id);
            let is = |state: &State| {
                let from = state.floating.get(&id).copied();
                (state.held_as_it_is(id).unwrap(), from)
            };
            let placed = is(&state);
            let frame = placed.0.geometry;
            let press = (frame.x + frame.width / 2, frame.y + 10);
            let near = (press.0 + LOOSEN_AFTER - 1, press.1 - LOOSEN_AFTER + 1);

            state.handle_pointer(PointerEvent::Press { id, pointer: press });
            state.handle_pointer(PointerEvent::Motion { pointer: near });
            assert_eq!(state.snap_preview, None, "{name}");
            state.handle_pointer(PointerEvent::Release { pointer: near });
            assert_eq!(is(&state), placed, "{name}: a click");
            assert_eq!(state.drag.window_id(), None, "{name}: a click");

            for is_cancelled in [true, false] {
                state.handle_pointer(PointerEvent::Press { id, pointer: press });
                let to = (press.0 - 100, press.1 + 200);
                for pointer in [(press.0, press.1 + LOOSEN_AFTER), to] {
                    state.handle_pointer(PointerEvent::Motion { pointer });
                    let w = state.window_manager.get(id).unwrap();
                    let shown = Rectangle {
                        x: pointer.0 - 150,
                        y: pointer.1 - 10,
                        ..floating
                    };
                    assert_eq!(state.shown_geometry(w), shown, "{name}");
                }
                if is_cancelled {
                    assert!(state.cancel_grab());
                    assert_eq!(is(&state), placed, "{name}: cancelled");
                    continue;
                }
                state.handle_pointer(PointerEvent::Release { pointer: to });
                let now = is(&state);
                let geometry = Rectangle {
                    x: to.0 - 150,
                    y: to.1 - 10,
                    ..floating
                };
                assert_eq!(now.0.geometry, geometry, "{name}");
                assert!(!now.0.is_maximized && !now.0.is_snapped, "{name}");
                assert_eq!(now.1, None, "{name}");
                // The next one had no place to be taken off.
                let press = (geometry.x + 20, geometry.y + 5);
                state.handle_pointer(PointerEvent::Press { id, pointer: press });
                state.handle_pointer(PointerEvent::Motion {
                    pointer: (400, 500),
                });
                assert!(state.cancel_grab());
                assert_eq!(is(&state), now, "{name}: cancelled later");
            }
        }
    }

    /// Where a window is, and where it floats, after any few of the things that place it. This
    /// is the rule, and not how the code goes about it: a window floats, or is maximized or
    /// snapped; it comes back to where it last floated; and it is fullscreen over any of that. A
    /// drag or resize that does not end by the release never was, but for a resize that ends by a
    /// setting.
    // Mutation checks: remember anew at each of them, or at the snap of a drag that took it off
    // its place; stay maximized when snapped; place a fullscreen window at once; keep a resized
    // one snapped; leave the grab as it is for a key, for another setting, or when hidden.
    #[test]
    fn a_window_comes_back_to_where_it_last_floated() {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Place {
            Floats,
            Maximized(Rectangle),
            Snapped(Rectangle),
        }
        #[derive(Clone, Copy, Debug)]
        enum Then {
            Release,
            Escape,
            Setting,
            Hide,
            Maximize,
            Snap,
            Fullscreen,
            Restore,
        }
        #[derive(Clone, Copy, Debug)]
        enum Act {
            Maximize,
            Snap,
            Restore,
            Fullscreen,
            DragToEdge,
            Drag(Then),
            Resize(Then),
        }
        const ACTS: [Act; 21] = [
            Act::Maximize,
            Act::Snap,
            Act::Restore,
            Act::Fullscreen,
            Act::DragToEdge,
            Act::Drag(Then::Release),
            Act::Drag(Then::Escape),
            Act::Drag(Then::Setting),
            Act::Drag(Then::Hide),
            Act::Drag(Then::Maximize),
            Act::Drag(Then::Snap),
            Act::Drag(Then::Fullscreen),
            Act::Drag(Then::Restore),
            Act::Resize(Then::Release),
            Act::Resize(Then::Escape),
            Act::Resize(Then::Hide),
            Act::Resize(Then::Maximize),
            Act::Resize(Then::Snap),
            Act::Resize(Then::Fullscreen),
            Act::Resize(Then::Restore),
            // Keeps the size that it has by then.
            Act::Resize(Then::Setting),
        ];
        const OUTPUT: Rectangle = Rectangle {
            x: 0,
            y: 0,
            width: 1000,
            height: 800,
        };
        const TO: (i32, i32) = (500, 400);
        let start = Rectangle {
            x: 100,
            y: 100,
            width: 300,
            height: 200,
        };

        for run in 0..ACTS.len().pow(3) {
            let acts = [0, 1, 2].map(|i| ACTS[run / ACTS.len().pow(i) % ACTS.len()]);
            let (mut state, _rx) = state_with_output(OUTPUT.width, OUTPUT.height);
            let key = crate::wayland::ToplevelKey::for_test(1);
            state.new_toplevel(key, "a", "A", 1);
            let id = state.wayland.window_for(key).unwrap();
            state.window_manager.set_geometry(id, start).unwrap();
            let (mut place, mut floating, mut is_fullscreen) = (Place::Floats, start, false);

            for (step, act) in acts.into_iter().enumerate() {
                let case = format!("{:?}", &acts[..=step]);
                let maximized = |state: &State| {
                    let gap = state.config.appearance.snap_gap;
                    Place::Maximized(layout::maximized_geometry(OUTPUT, gap))
                };
                let snapped = |state: &State, zone| {
                    let gap = state.config.appearance.snap_gap;
                    Place::Snapped(layout::snapped_geometry(OUTPUT, zone, gap))
                };
                let frame = match place {
                    Place::Floats => floating,
                    Place::Maximized(frame) | Place::Snapped(frame) => frame,
                };
                let press = (frame.x + frame.width / 2, frame.y + 10);
                let is_maximized = matches!(place, Place::Maximized(_));
                let then = match act {
                    Act::Maximize => {
                        state.toggle_maximized(id).unwrap();
                        place = match place {
                            Place::Maximized(_) => Place::Floats,
                            _ => maximized(&state),
                        };
                        None
                    }
                    Act::Snap => {
                        state.snap(id, SnapZone::Right).unwrap();
                        place = snapped(&state, SnapZone::Right);
                        None
                    }
                    Act::Restore => {
                        state.snap_restore(id).unwrap();
                        place = Place::Floats;
                        None
                    }
                    Act::Fullscreen => {
                        state.toggle_fullscreen(id).unwrap();
                        is_fullscreen = !is_fullscreen;
                        None
                    }
                    // There is no title bar, and a client may do neither.
                    Act::DragToEdge | Act::Drag(_) | Act::Resize(_) if is_fullscreen => None,
                    Act::Resize(_) if is_maximized => None,
                    Act::DragToEdge => {
                        let edge = (2, 400);
                        state.handle_pointer(PointerEvent::Press { id, pointer: press });
                        state.handle_pointer(PointerEvent::Motion { pointer: TO });
                        state.handle_pointer(PointerEvent::Motion { pointer: edge });
                        state.handle_pointer(PointerEvent::Release { pointer: edge });
                        place = snapped(&state, SnapZone::Left);
                        None
                    }
                    Act::Drag(then) => {
                        state.handle_pointer(PointerEvent::Press { id, pointer: press });
                        for pointer in [(480, 390), TO] {
                            state.handle_pointer(PointerEvent::Motion { pointer });
                        }
                        assert_eq!(state.drag.window_id(), Some(id), "{case}");
                        Some((then, TO))
                    }
                    Act::Resize(then) => {
                        let edges = input::ResizeEdges {
                            right: true,
                            ..Default::default()
                        };
                        let pointer = (press.0 + 40, press.1);
                        state.resize.begin(id, edges, frame, press);
                        state.held = state.held_as_it_is(id);
                        state.handle_pointer(PointerEvent::Motion { pointer });
                        assert_ne!(state.window_manager.get(id).unwrap().geometry, frame);
                        Some((then, pointer))
                    }
                };
                if let Some((then, pointer)) = then {
                    let resizes = matches!(act, Act::Resize(_));
                    let mut is_let_go = false;
                    match then {
                        Then::Release => is_let_go = true,
                        Then::Escape => assert!(state.cancel_grab(), "{case}"),
                        Then::Setting => {
                            let mut config = state.config.clone();
                            config.appearance.snap_gap += 1;
                            state.apply_config(config);
                            is_let_go = resizes;
                        }
                        Then::Hide => {
                            state.set_minimized_and_reconcile(id, true).unwrap();
                            state.set_minimized_and_reconcile(id, false).unwrap();
                        }
                        Then::Maximize => {
                            state.set_maximized_target(id, true).unwrap();
                            if !is_maximized {
                                place = maximized(&state);
                            }
                        }
                        Then::Snap => {
                            state.snap(id, SnapZone::Right).unwrap();
                            place = snapped(&state, SnapZone::Right);
                        }
                        Then::Fullscreen => {
                            state.toggle_fullscreen(id).unwrap();
                            is_fullscreen = true;
                        }
                        Then::Restore => {
                            state.snap_restore(id).unwrap();
                            place = Place::Floats;
                        }
                    }
                    let grabbed = state.drag.window_id().or(state.resize.window_id());
                    let goes_on = matches!(then, Then::Release);
                    assert_eq!(grabbed.is_some(), goes_on, "{case}");
                    state.handle_pointer(PointerEvent::Release { pointer });
                    if is_let_go {
                        place = Place::Floats;
                        floating = if resizes {
                            let width = frame.width + 40;
                            Rectangle { width, ..frame }
                        } else {
                            let left = frame.width / 2 * floating.width / frame.width;
                            Rectangle {
                                x: TO.0 - left,
                                y: TO.1 - 10,
                                ..floating
                            }
                        };
                    }
                }

                let w = state.window_manager.get(id).unwrap();
                let (is, shown) = match place {
                    Place::Floats => ((false, false), floating),
                    Place::Maximized(frame) => ((true, false), frame),
                    Place::Snapped(frame) => ((false, true), frame),
                };
                let shown = if is_fullscreen { OUTPUT } else { shown };
                assert_eq!(state.shown_geometry(w), shown, "{case}");
                assert_eq!(w.geometry, shown, "{case}");
                assert_eq!(w.fullscreen, is_fullscreen, "{case}");
                let held = state.held_as_it_is(id).unwrap();
                assert_eq!((held.is_maximized, held.is_snapped), is, "{case}");
            }
        }
    }

    // --- Review fix-round tests (task-11-review.md) ---

    /// Important #1: a session's entry list is frozen at `start()` and used
    /// for the whole session even if `window_manager` changes underneath it
    /// mid-cycle -- stepping must not panic or desync just because a window
    /// in the frozen list got removed.
    #[test]
    fn alt_tab_session_survives_churn_and_ends_cleanly() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let a = state.window_manager.add_window("a", "a", 1, DEFAULT_GEO);
        let b = state.window_manager.add_window("b", "b", 2, DEFAULT_GEO);
        let c = state.window_manager.add_window("c", "c", 3, DEFAULT_GEO);
        // `alt_tab_entries()` is in the order of use: [c, b, a]. First cycle
        // starts the session and focuses entries[1] = b.
        state.apply_action("cycle:alt_tab").unwrap();
        assert!(state.alt_tab.is_active());
        assert!(state.window_manager.get(b).unwrap().focused);

        // Churn mid-session: a window in the frozen entry list disappears.
        state.window_manager.remove_window(a);

        // Stepping must not panic even though the stored entries still
        // reference the now-gone `a` (index 2); `WindowManager::focus`
        // quietly no-ops on a missing id instead of this call failing.
        state.apply_action("cycle:alt_tab").unwrap(); // steps to index 2 (a, gone)
        state.apply_action("cycle:alt_tab").unwrap(); // steps to index 0 (c)
        assert!(state.alt_tab.is_active());
        assert_eq!(
            state.alt_tab.entries().len(),
            3,
            "entry list must stay frozen across churn"
        );
        assert!(state.window_manager.get(c).unwrap().focused);

        // Drain events so we can inspect exactly what `end_alt_tab` sends.
        let _ = rx.try_iter().count();
        state.end_alt_tab();
        assert!(!state.alt_tab.is_active());
        let events: Vec<_> = rx.try_iter().collect();
        assert!(
            events.iter().any(|e| matches!(
                e.event,
                Event::AltTabState(AltTabState { active: false, .. })
            )),
            "end_alt_tab must emit a terminal AltTabState so the shell overlay can dismiss"
        );

        // A no-op call afterwards must not emit a second terminal event.
        state.end_alt_tab();
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn end_alt_tab_is_a_noop_when_no_session_is_active() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        assert!(!state.alt_tab.is_active());
        state.end_alt_tab();
        assert!(
            rx.try_recv().is_err(),
            "no session was active, nothing should be emitted"
        );
    }

    /// Important #2: `saved_geometry` used to be a single map shared by
    /// `toggle_fullscreen` and `snap`; snapping then fullscreening a window
    /// clobbered the pre-snap restore point with the snapped geometry, and
    /// `snap_restore` after exiting fullscreen silently did nothing.
    #[test]
    fn snap_then_fullscreen_then_unfullscreen_then_snap_restore_round_trips() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.outputs.insert(
            0,
            OutputSurface::new(Rectangle {
                x: 0,
                y: 0,
                width: 1000,
                height: 800,
            }),
        );
        let original = Rectangle {
            x: 50,
            y: 60,
            width: 300,
            height: 200,
        };
        let id = state.window_manager.add_window("app", "t", 1, original);
        state.window_manager.focus(id).unwrap();

        state.snap(id, SnapZone::Left).unwrap();
        assert_eq!(
            state.window_manager.get(id).unwrap().geometry.width,
            1000 / 2 - 16
        );

        state.toggle_fullscreen(id).unwrap(); // enter fullscreen from the snapped geometry
        assert!(state.window_manager.get(id).unwrap().fullscreen);
        state.toggle_fullscreen(id).unwrap(); // exit fullscreen
        assert!(!state.window_manager.get(id).unwrap().fullscreen);
        // Exiting fullscreen must restore the *snapped* geometry, not the
        // pre-snap original -- fullscreen's own restore point is untouched
        // by snap's map.
        assert_eq!(
            state.window_manager.get(id).unwrap().geometry.width,
            1000 / 2 - 16
        );

        state.snap_restore(id).unwrap();
        assert_eq!(state.window_manager.get(id).unwrap().geometry, original);
    }

    /// A live reload must PRESERVE every window row and its client -- no
    /// `WindowClosed` burst -- while still swapping in the new appearance.
    /// This is the M3 contract that replaced the old "rebuild the manager
    /// and close everything" behavior.
    #[test]
    fn apply_config_preserves_windows_and_does_not_close_them() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        let a = state.window_manager.add_window(
            "a",
            "a",
            1,
            Rectangle {
                x: 0,
                y: 0,
                width: 100,
                height: 100,
            },
        );
        let b = state.window_manager.add_window(
            "b",
            "b",
            1,
            Rectangle {
                x: 10,
                y: 10,
                width: 100,
                height: 100,
            },
        );
        let mut cfg = icedtea_registry_schema::default_config();
        cfg.appearance.palette.background = "#123456".into();
        let events = state.apply_config(cfg);
        assert!(
            state.window_manager.get(a).is_some() && state.window_manager.get(b).is_some(),
            "windows survive a reload"
        );
        assert!(
            !events.iter().any(|e| matches!(e, Event::WindowClosed(_))),
            "no WindowClosed burst on reload"
        );
        assert_eq!(state.config.appearance.palette.background, "#123456");
    }

    /// A post-reload `add_window` must never reuse a pre-reload id: because
    /// the manager is no longer rebuilt, `next_id` advances monotonically on
    /// its own without any explicit floor.
    #[test]
    fn apply_config_keeps_id_counter_monotonic() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let a = state.window_manager.add_window("a", "a", 1, DEFAULT_GEO);
        let b = state.window_manager.add_window("b", "b", 2, DEFAULT_GEO);
        let _ = state.apply_config(icedtea_registry_schema::default_config());
        let c = state.window_manager.add_window("c", "c", 3, DEFAULT_GEO);
        assert!(c.0 > a.0 && c.0 > b.0, "ids never regress across a reload");
    }

    /// Important #4: `n - 1` on a `u32` action argument must never panic,
    /// and an out-of-range workspace index must be a reported failure, not
    /// a silent no-op success.
    #[test]
    fn workspace_zero_does_not_panic_and_fails_cleanly() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        assert_eq!(state.apply_action("workspace:0"), None);
        assert_eq!(
            state.window_manager.active_workspace(),
            0,
            "a failed switch must not move the active workspace"
        );
    }

    #[test]
    fn workspace_out_of_range_fails_instead_of_reporting_success() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        // Default config has 4 workspaces (registry-schema/src/lib.rs); 99 is
        // well out of range.
        assert_eq!(state.apply_action("workspace:99"), None);
        assert_eq!(state.window_manager.active_workspace(), 0);
    }

    #[test]
    fn move_to_workspace_zero_does_not_panic_and_fails_cleanly() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.window_manager.add_window("app", "t", 1, DEFAULT_GEO);
        assert_eq!(state.apply_action("move_to_workspace:0"), None);
    }

    // --- Re-review fix-round tests (task-11-review.md round 2) ---

    /// Important #2: pressing an unfocused window must focus it, and that
    /// focus must take effect *before* the decoration action for the same
    /// click is evaluated (so the click that raises a window can also act
    /// on it in one motion, matching ordinary click-to-focus behavior).
    #[test]
    fn press_on_unfocused_window_focuses_then_hits_its_decorations() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let a_geo = Rectangle {
            x: 0,
            y: 0,
            width: 640,
            height: 400,
        };
        let a = state.window_manager.add_window("a", "a", 1, a_geo);
        let b = state.window_manager.add_window(
            "b",
            "b",
            2,
            Rectangle {
                x: 700,
                y: 0,
                width: 640,
                height: 400,
            },
        );
        // `b` was added last, so it's focused; `a` is not.
        assert!(!state.window_manager.get(a).unwrap().focused);
        assert!(state.window_manager.get(b).unwrap().focused);

        // Press on `a`'s title bar (not a button): before the fix,
        // `decoration_action_for` would gate on `a.focused` (false) and
        // this whole call would return `None`, doing nothing.
        state
            .handle_pointer(PointerEvent::Press {
                id: a,
                pointer: (20, 5),
            })
            .unwrap();
        assert!(state.window_manager.get(a).unwrap().focused);
        assert!(!state.window_manager.get(b).unwrap().focused);

        // Now that `a` is focused, a press on its close button must close
        // it -- proving the *same* click sequence both focuses and acts.
        let close_pt = (a_geo.x + a_geo.width - 5, a_geo.y + 5);
        state
            .handle_pointer(PointerEvent::Press {
                id: a,
                pointer: close_pt,
            })
            .unwrap();
        assert!(state.window_manager.get(a).is_none());
    }

    /// What the user is in the middle of ends only with a change of the settings that it goes
    /// by. Anybody may save any other at any time.
    // Mutation checks: end each of them always, or never; go by the bindings or the
    // workspaces only.
    #[test]
    fn a_reload_ends_only_what_goes_by_a_setting_that_changed() {
        type Change = fn(&mut Config);
        let cases: [(&str, Change, bool, bool); 7] = [
            ("nothing", |_| {}, true, true),
            (
                "others",
                |cfg| {
                    cfg.appearance.wallpaper = Some("/other.png".into());
                    cfg.appearance.palette.accent = "#ffffff".into();
                    cfg.behavior.raise_on_focus = !cfg.behavior.raise_on_focus;
                    cfg.launcher.pinned.push("other".into());
                },
                true,
                true,
            ),
            ("displays", |cfg| cfg.displays.clear(), true, true),
            ("snap", |cfg| cfg.behavior.snap_enabled ^= true, false, true),
            ("gap", |cfg| cfg.appearance.snap_gap += 1, false, true),
            ("keys", |cfg| cfg.keybindings.clear(), true, false),
            (
                "workspaces",
                |cfg| cfg.workspace_names.push("more".into()),
                true,
                false,
            ),
        ];
        for ((name, change, drags, cycles), resizes) in cases
            .into_iter()
            .flat_map(|case| [(case, false), (case, true)])
        {
            let (tx, _rx) = crossbeam_channel::unbounded();
            let mut state = State::new(default_config(), tx);
            state.outputs.insert(
                0,
                OutputSurface::new(Rectangle {
                    x: 0,
                    y: 0,
                    width: 1000,
                    height: 800,
                }),
            );
            state.arrange_layers();
            let a = state.window_manager.add_window("a", "a", 1, DEFAULT_GEO);
            let b = state.window_manager.add_window("b", "b", 2, DEFAULT_GEO);

            if resizes {
                let right = input::ResizeEdges {
                    right: true,
                    ..Default::default()
                };
                state.resize.begin(a, right, DEFAULT_GEO, (5, 5));
            } else {
                state.drag.begin(a, (5, 5));
                state.snap_preview = Some(Rectangle {
                    x: 0,
                    y: 0,
                    width: 500,
                    height: 800,
                });
            }
            state.alt_tab.start(vec![a, b]);

            let mut cfg = state.config.clone();
            change(&mut cfg);
            let events = state.apply_reloaded_config(cfg.clone());

            assert_eq!(state.config, cfg, "{name}");
            let (resized, drags) = (drags && resizes, drags && !resizes);
            assert_eq!(state.drag.window_id().is_some(), drags, "{name}");
            assert_eq!(state.snap_preview.is_some(), drags, "{name}");
            assert_eq!(state.resize.window_id().is_some(), resized, "{name}");
            assert_eq!(state.alt_tab.is_active(), cycles, "{name}");
            let ended = |event: &Event| {
                matches!(event, Event::AltTabState(AltTabState { active: false, .. }))
            };
            assert_eq!(events.iter().any(ended), !cycles, "{name}");
            let is_reload = |event: &&Event| matches!(event, Event::ConfigReloaded(_));
            assert_eq!(events.iter().filter(is_reload).count(), 1, "{name}");
        }
    }

    /// A reload that read an output before the change that was made here has been saved does not
    /// take that back. It would come up at the next hotplug. Of all others, and of that one from
    /// then on, it tells what somebody else has stored.
    // Mutation checks: take all that is stored, or none of it; forget it once it is saved, or
    // never.
    #[test]
    fn a_reload_does_not_take_back_a_display_that_was_changed_here() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let store = icedtea_registry::Store::in_memory(icedtea_registry_schema::schema()).unwrap();
        let store = std::sync::Arc::new(std::sync::Mutex::new(store));
        let hangs = std::sync::Arc::new(AtomicBool::new(true));
        let is_held = std::sync::Arc::clone(&hangs);
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.registry = Some(Registry::direct_failing(store, move |_, _| {
            while is_held.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            false
        }));
        state.upsert_displays_from_heads(&[head("DP-1", true), head("DP-2", true)]);
        let mut stored = state.config.clone();
        for display in &mut stored.displays {
            display.scale = 3.0;
        }
        let scales = |state: &mut State| {
            let _ = state.apply_reloaded_config(stored.clone());
            let displays = state.config.displays.iter();
            displays.map(|it| it.scale).collect::<Vec<_>>()
        };
        state.spawn_config_save(&["DP-1"]);
        for _ in 0..2 {
            state.forget_saved_displays();
            assert_eq!(scales(&mut state), [1.0, 3.0], "it is not saved yet");
        }
        // This one began to read before it was saved.
        state.forget_saved_displays();
        hangs.store(false, Ordering::SeqCst);
        let start = std::time::Instant::now();
        while state.display_saves.1.lock().unwrap().is_empty() {
            assert!(start.elapsed().as_secs() < 20, "it is not saved");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(scales(&mut state), [1.0, 3.0], "it was read before");
        state.forget_saved_displays();
        assert_eq!(scales(&mut state), [3.0, 3.0]);
    }

    /// Important #4: `snapshot().seq` must never go backwards across a
    /// reload, and `State::emit` (used for `AltTabState`) must advance the
    /// same counter as every other event.
    #[test]
    fn apply_config_does_not_regress_seq() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.window_manager.add_window("a", "a", 1, DEFAULT_GEO);
        state.window_manager.add_window("b", "b", 2, DEFAULT_GEO);
        let seq_before = state.window_manager.snapshot().seq;
        assert!(seq_before > 0);

        let _ = state.apply_config(icedtea_registry_schema::default_config());

        assert!(
            state.window_manager.snapshot().seq >= seq_before,
            "a fresh WindowManager's seq must be floored at the pre-reload high-water mark"
        );
    }

    #[test]
    fn emit_advances_seq() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let seq_before = state.window_manager.snapshot().seq;
        state.emit(Event::AltTabState(AltTabState {
            active: true,
            entries: vec![],
            index: 0,
        }));
        assert!(
            state.window_manager.snapshot().seq > seq_before,
            "State::emit must bump seq like every other pending-event producer"
        );
    }

    // --- Re-review fix-round-3 tests (task-11-review.md round 3) ---

    /// Important #1: a reload mid-alt-tab-cycle must emit the terminal
    /// `AltTabState{active: false, ..}` so a shell overlay rendered from
    /// the session's last `active: true` event has a dismiss signal,
    /// instead of `apply_config` just silently resetting the machine.
    #[test]
    fn apply_config_mid_cycle_emits_alt_tab_inactive() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.window_manager.add_window("a", "a", 1, DEFAULT_GEO);
        state.window_manager.add_window("b", "b", 2, DEFAULT_GEO);
        state.apply_action("cycle:alt_tab").unwrap();
        assert!(state.alt_tab.is_active());

        let mut cfg = icedtea_registry_schema::default_config();
        cfg.keybindings.clear();
        let events = state.apply_config(cfg);

        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::AltTabState(AltTabState { active: false, .. }))),
            "reload mid-cycle must emit the terminal AltTabState"
        );
        assert!(!state.alt_tab.is_active());
    }

    #[test]
    fn apply_config_when_alt_tab_inactive_emits_no_extra_alt_tab_state() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        assert!(!state.alt_tab.is_active());
        let events = state.apply_config(icedtea_registry_schema::default_config());
        assert!(!events.iter().any(|e| matches!(e, Event::AltTabState(_))));
    }

    /// Minor #2: `handle_pointer_press`'s `focus()` mutation must flush
    /// immediately, not get deferred by an early `?`-return further down
    /// the same function (e.g. `decoration_action_for` returning `None`
    /// for a fullscreen window).
    #[test]
    fn press_on_unfocused_fullscreen_window_flushes_focus_immediately() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.outputs.insert(
            0,
            OutputSurface::new(Rectangle {
                x: 0,
                y: 0,
                width: 1000,
                height: 800,
            }),
        );
        let a = state.window_manager.add_window("a", "a", 1, DEFAULT_GEO);
        let _b = state.window_manager.add_window("b", "b", 2, DEFAULT_GEO);
        state.window_manager.set_fullscreen(a, true).unwrap();
        let _ = rx.try_iter().count(); // drain setup events
        assert!(
            !state.window_manager.get(a).unwrap().focused,
            "b was added last and is focused, not a"
        );

        // `decoration_action_for` returns `None` for a fullscreen window,
        // so this call itself returns `None` -- but the focus mutation
        // must already be visible on the channel by the time it does.
        assert_eq!(
            state.handle_pointer(PointerEvent::Press {
                id: a,
                pointer: (20, 5)
            }),
            None
        );
        assert!(state.window_manager.get(a).unwrap().focused);
        let events: Vec<_> = rx.try_iter().collect();
        assert!(
            events
                .iter()
                .any(|e| matches!(&e.event, Event::WindowUpdated { id, update } if *id == a && update.focused == Some(true))),
            "focus event must be flushed immediately, not deferred until an unrelated later flush"
        );
    }

    // --- Task 13: config hot reload over `ReloadConfig` ---

    #[test]
    fn reload_config_applies_new_workspaces_and_emits() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        // Persist a config with different workspace names, then reload.
        let dir = tempfile::tempdir().unwrap();
        let registry = direct_registry(&dir.path().join("registry.redb"));
        let mut cfg = icedtea_registry_schema::default_config();
        cfg.workspace_names = vec!["A".into(), "B".into(), "C".into()];
        cfg.save(&registry).unwrap();

        state.registry = Some(registry);
        let events = state.reload_config_from_disk();
        assert_eq!(state.window_manager.workspace_info().len(), 3);
        assert!(events.iter().any(|e| matches!(e, Event::ConfigReloaded(_))));
        let emitted = rx.try_iter().collect::<Vec<_>>();
        assert!(
            emitted
                .iter()
                .any(|e| matches!(e.event, Event::ConfigReloaded(_)))
        );
    }

    /// `handle_command`'s `ReloadConfig` arm must go through the async
    /// worker path -- it only spawns a thread and returns, never blocking
    /// on the load itself -- and must be a harmless no-op when
    /// `config_reload_tx` hasn't been wired (as in every other test in this
    /// module, which never call `set_config_reload_sender`).
    #[test]
    fn handle_command_reload_without_sender_wired_is_a_harmless_noop() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        assert_eq!(
            state.handle_command(crate::dbus::DbCommand::ReloadConfig),
            Some(())
        );
    }

    /// The async worker path actually delivers a reloaded config back to
    /// the channel `set_config_reload_sender` was given, and
    /// `apply_reloaded_config` applies + emits it exactly like the sync
    /// path.
    #[test]
    fn handle_command_reload_spawns_worker_that_delivers_config() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);

        let dir = tempfile::tempdir().unwrap();
        let registry = direct_registry(&dir.path().join("registry.redb"));
        let mut cfg = icedtea_registry_schema::default_config();
        cfg.workspace_names = vec!["X".into(), "Y".into()];
        cfg.save(&registry).unwrap();
        state.registry = Some(registry);

        let (reload_tx, reload_rx) = crossbeam_channel::unbounded::<Option<Config>>();
        state.set_config_reload_sender(reload_tx);

        assert_eq!(
            state.handle_command(crate::dbus::DbCommand::ReloadConfig),
            Some(())
        );

        // The worker thread runs off-loop; block briefly for its result
        // (mirrors how `drain_config_reload` would pick it up on the next
        // turn).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut received = None;
        while std::time::Instant::now() < deadline {
            match reload_rx.try_recv() {
                Ok(cfg) => {
                    received = cfg;
                    break;
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {
                    std::thread::sleep(std::time::Duration::from_millis(5))
                }
                Err(crossbeam_channel::TryRecvError::Disconnected) => break,
            }
        }
        let cfg = received.expect("worker thread must deliver a Config over the reload channel");
        assert_eq!(cfg.workspace_names, vec!["X".to_string(), "Y".to_string()]);

        state.apply_reloaded_config(cfg);
        assert_eq!(state.window_manager.workspace_info().len(), 2);
        let emitted = rx.try_iter().collect::<Vec<_>>();
        assert!(
            emitted
                .iter()
                .any(|e| matches!(e.event, Event::ConfigReloaded(_)))
        );
    }

    /// The keybinding-triggered `"reload"` action (`SUPER+SHIFT+r` by
    /// default) must go through the exact same async worker path as the
    /// D-Bus `ReloadConfig` command -- per the task-13 threading
    /// requirement, neither may block the render loop with redb I/O.
    #[test]
    fn apply_action_reload_spawns_worker_that_delivers_config() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);

        let dir = tempfile::tempdir().unwrap();
        let registry = direct_registry(&dir.path().join("registry.redb"));
        let mut cfg = icedtea_registry_schema::default_config();
        cfg.workspace_names = vec!["P".into(), "Q".into()];
        cfg.save(&registry).unwrap();
        state.registry = Some(registry);

        let (reload_tx, reload_rx) = crossbeam_channel::unbounded::<Option<Config>>();
        state.set_config_reload_sender(reload_tx);

        assert_eq!(state.apply_action("reload"), Some(()));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut received = None;
        while std::time::Instant::now() < deadline {
            match reload_rx.try_recv() {
                Ok(cfg) => {
                    received = cfg;
                    break;
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {
                    std::thread::sleep(std::time::Duration::from_millis(5))
                }
                Err(crossbeam_channel::TryRecvError::Disconnected) => break,
            }
        }
        let cfg = received.expect("worker thread must deliver a Config over the reload channel");
        assert_eq!(cfg.workspace_names, vec!["P".to_string(), "Q".to_string()]);
    }

    #[test]
    fn apply_action_reload_without_sender_wired_is_a_harmless_noop() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        assert_eq!(state.apply_action("reload"), Some(()));
    }

    // --- Final-review fix-round tests ---

    fn state_with_output(
        width: i32,
        height: i32,
    ) -> (State, crossbeam_channel::Receiver<SeqEvent>) {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.outputs.insert(
            0,
            OutputSurface::new(Rectangle {
                x: 0,
                y: 0,
                width,
                height,
            }),
        );
        (state, rx)
    }

    /// C1/I5: maximize computes and applies real geometry against its own
    /// restore slot, and toggling back returns exactly the pre-maximize
    /// geometry -- it used to flip a flag and nothing else.
    #[test]
    fn maximize_applies_output_geometry_and_restores_it() {
        let (mut state, _rx) = state_with_output(1000, 800);
        let original = Rectangle {
            x: 40,
            y: 50,
            width: 300,
            height: 200,
        };
        let id = state.window_manager.add_window("app", "t", 1, original);

        state.toggle_maximized(id).unwrap();
        let w = state.window_manager.get(id).unwrap();
        assert!(w.maximized);
        assert_eq!(
            w.geometry,
            layout::maximized_geometry(
                Rectangle {
                    x: 0,
                    y: 0,
                    width: 1000,
                    height: 800
                },
                8
            )
        );

        state.toggle_maximized(id).unwrap();
        let w = state.window_manager.get(id).unwrap();
        assert!(!w.maximized);
        assert_eq!(w.geometry, original);
    }

    /// A window that is maximized below its being fullscreen fits the space there is for it
    /// once it is not fullscreen any more, and covers the output until then.
    // Mutation check: give it that place at once.
    #[test]
    fn a_fullscreen_window_stays_so_as_the_space_below_it_changes() {
        let (mut state, _rx) = state_with_output(1000, 800);
        let output = state.outputs[&0].geometry;
        let id = state.window_manager.add_window("app", "t", 1, DEFAULT_GEO);
        state.set_maximized_target(id, true).unwrap();
        state.set_fullscreen_target(id, true).unwrap();
        state.config.appearance.snap_gap += 5;
        state.arrange_layers();
        assert_eq!(state.window_manager.get(id).unwrap().geometry, output);
        state.set_fullscreen_target(id, false).unwrap();
        let gap = state.config.appearance.snap_gap;
        let expected = layout::maximized_geometry(output, gap);
        assert_eq!(state.window_manager.get(id).unwrap().geometry, expected);
    }

    /// I5: `MaximizeWindow` over D-Bus is not a visual no-op any more, and
    /// an explicit target that already holds stays a no-op (it must not
    /// re-save the current geometry as a fresh restore point).
    #[test]
    fn maximize_command_is_idempotent_on_its_target() {
        let (mut state, _rx) = state_with_output(1000, 800);
        let original = Rectangle {
            x: 40,
            y: 50,
            width: 300,
            height: 200,
        };
        let id = state.window_manager.add_window("app", "t", 1, original);
        state
            .handle_command(crate::dbus::DbCommand::Maximize(id, true))
            .unwrap();
        let maximized = state.window_manager.get(id).unwrap().geometry;
        state
            .handle_command(crate::dbus::DbCommand::Maximize(id, true))
            .unwrap();
        assert_eq!(state.window_manager.get(id).unwrap().geometry, maximized);
        state
            .handle_command(crate::dbus::DbCommand::Maximize(id, false))
            .unwrap();
        assert_eq!(
            state.window_manager.get(id).unwrap().geometry,
            original,
            "the restore point survived the no-op"
        );
    }

    /// H1: `set_maximized_target` resolves the output via the window's own
    /// frame center (`output_for_window`), not the pointer -- with two
    /// outputs and no runtime attached, `output_for_pointer`'s own fallback
    /// is the *lowest* index (output 0), which is exactly the wrong output
    /// for a window that lives on output 1. Reached from client requests
    /// and `DbCommand::Maximize`, neither of which carries any pointer
    /// correlation with the target window at all.
    #[test]
    fn set_maximized_target_resolves_via_the_windows_own_output_not_the_pointer() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.config.appearance.snap_gap = 0;
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        state.create_output(
            1,
            Rectangle {
                x: 800,
                y: 0,
                width: 800,
                height: 600,
            },
        );

        let id = state.window_manager.add_window(
            "app",
            "t",
            1,
            Rectangle {
                x: 810,
                y: 10,
                width: 300,
                height: 200,
            },
        );
        state.set_maximized_target(id, true).unwrap();

        let geo = state.window_manager.get(id).unwrap().geometry;
        assert_eq!(
            geo, state.outputs[&1].usable,
            "must maximize onto output 1's usable rect, not output 0's"
        );
        assert!(
            geo.x >= 800,
            "must not have resolved onto output 0, got {geo:?}"
        );
    }

    /// H1's fullscreen counterpart: `set_fullscreen_target` resolves via the
    /// window's own frame center too, and keeps `.geometry` (not `.usable`)
    /// once it does -- fullscreen covers panels by definition.
    #[test]
    fn set_fullscreen_target_resolves_via_the_windows_own_output_not_the_pointer() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        state.create_output(
            1,
            Rectangle {
                x: 800,
                y: 0,
                width: 800,
                height: 600,
            },
        );

        let id = state.window_manager.add_window(
            "app",
            "t",
            1,
            Rectangle {
                x: 810,
                y: 10,
                width: 300,
                height: 200,
            },
        );
        state.set_fullscreen_target(id, true).unwrap();

        let geo = state.window_manager.get(id).unwrap().geometry;
        assert_eq!(
            geo, state.outputs[&1].geometry,
            "must fullscreen onto output 1's geometry, not output 0's"
        );
        assert!(
            geo.x >= 800,
            "must not have resolved onto output 0, got {geo:?}"
        );
    }

    /// Re-review Important 1: `DbCommand::Minimize` goes through the same
    /// implementation as the title-bar button, so minimizing the focused
    /// window over D-Bus (the taskbar path) hands focus to the workspace's
    /// MRU successor instead of leaving the model's focus pointer on a
    /// now-invisible window and the keyboard dead.
    #[test]
    fn dbus_minimize_of_focused_window_hands_focus_to_successor() {
        let (mut state, _rx) = state_with_output(1000, 800);
        let geo = Rectangle {
            x: 10,
            y: 10,
            width: 300,
            height: 200,
        };
        let a = state.window_manager.add_window("app", "a", 1, geo);
        let b = state.window_manager.add_window("app", "b", 2, geo);
        state.window_manager.focus(b).unwrap();

        state
            .handle_command(crate::dbus::DbCommand::Minimize(b, true))
            .unwrap();
        assert!(state.window_manager.get(b).unwrap().minimized);
        assert_eq!(
            state.window_manager.focused_window().map(|w| w.id),
            Some(a),
            "focus handed to the MRU successor, matching the title-bar button"
        );
    }

    /// Review B#1: `set_minimized_and_reconcile` drains its queued
    /// `WindowUpdated { minimized }` to D-Bus itself, so the
    /// `xwayland_request_minimize` trait path (an X11 app self-minimizing) --
    /// which does not flow through `handle_command`'s `emit_pending` tail --
    /// still notifies a subscribed taskbar. Driving the shared reconcile
    /// method directly reproduces that path without a live Xwayland.
    #[test]
    fn self_minimize_emits_the_window_update_to_dbus() {
        let (mut state, rx) = state_with_output(1000, 800);
        let geo = Rectangle {
            x: 10,
            y: 10,
            width: 300,
            height: 200,
        };
        let id = state.window_manager.add_window("app", "a", 1, geo);
        state.window_manager.focus(id).unwrap();
        state.emit_pending();
        while rx.try_recv().is_ok() {} // drain the open/focus events

        // The trait handler calls this directly (no `handle_command` tail).
        state.set_minimized_and_reconcile(id, true).unwrap();

        let saw_minimized = std::iter::from_fn(|| rx.try_recv().ok()).any(|e| {
            matches!(
                e.event,
                Event::WindowUpdated { id: wid, update }
                    if wid == id && update.minimized == Some(true)
            )
        });
        assert!(
            saw_minimized,
            "a self-minimize must emit WindowUpdated{{minimized:true}} to D-Bus"
        );
    }

    /// Review finding #1: `sync_scene` must re-raise windows bottom-to-top in
    /// reverse focus-MRU so the focused window (and its SSD) ends up on top after
    /// every window's decoration was rebuilt at the top of the band. The order is
    /// the visible windows, least-recently-focused first; a minimized window is
    /// excluded so it is never restacked while hidden.
    #[test]
    fn stacking_order_is_visible_windows_bottom_to_top() {
        let (mut state, _rx) = state_with_output(1000, 800);
        let geo = Rectangle {
            x: 0,
            y: 0,
            width: 200,
            height: 150,
        };
        let a = state.window_manager.add_window("app", "a", 1, geo);
        let b = state.window_manager.add_window("app", "b", 2, geo);
        let c = state.window_manager.add_window("app", "c", 3, geo);
        // Focus order a, b, c -> MRU is [c, b, a] (c on top), so bottom-to-top is
        // [a, b, c] with the focused c raised last (ending on top).
        state.window_manager.focus(a).unwrap();
        state.window_manager.focus(b).unwrap();
        state.window_manager.focus(c).unwrap();
        assert_eq!(state.stacking_order_bottom_to_top(), vec![a, b, c]);

        // A minimized window drops out (never restacked while hidden).
        state.window_manager.set_minimized(b, true).unwrap();
        assert_eq!(state.stacking_order_bottom_to_top(), vec![a, c]);
    }

    /// Review finding #7: closing a keyboard-holding OR submenu returns the
    /// keyboard to its still-open parent menu (the next entry down the stack),
    /// not the model toplevel. A single-slot design stole the keyboard from the
    /// parent; the stack keeps it.
    #[test]
    fn closing_a_submenu_returns_keyboard_to_its_parent_menu() {
        let (mut state, _rx) = state_with_output(1000, 800);
        let geo = Rectangle {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
        };
        let menu1 = wlr::XwaylandSurfaceId::dangling_nth_for_test(1);
        let menu2 = wlr::XwaylandSurfaceId::dangling_nth_for_test(2);
        state
            .override_redirect
            .insert(menu1, OverrideRedirectSurface { geometry: geo });
        state
            .override_redirect
            .insert(menu2, OverrideRedirectSurface { geometry: geo });
        // menu1 is the parent, menu2 the submenu currently holding the keyboard.
        state.or_keyboard_stack = vec![menu1, menu2];

        // Submenu closes: keyboard must return to the parent, not the model.
        state.remove_override_redirect(menu2);
        assert_eq!(
            state.or_keyboard_stack.last(),
            Some(&menu1),
            "closing the submenu must hand the keyboard back to its parent menu"
        );

        // A middle entry closing (parent dismissed while submenu still open)
        // leaves the current holder untouched.
        state
            .override_redirect
            .insert(menu2, OverrideRedirectSurface { geometry: geo });
        state.or_keyboard_stack = vec![menu1, menu2];
        state.remove_override_redirect(menu1);
        assert_eq!(
            state.or_keyboard_stack,
            vec![menu2],
            "closing the parent must splice it out and leave the submenu holding the keyboard"
        );

        // Closing the last pop-up empties the stack (model focus restored).
        state.remove_override_redirect(menu2);
        assert!(
            state.or_keyboard_stack.is_empty(),
            "closing the last OR pop-up must empty the keyboard stack"
        );
    }

    /// A layer surface and an X11 menu can both be there to take keys. It is
    /// the later one that does.
    #[test]
    fn an_x11_menu_closing_under_a_layer_leaves_the_keyboard_to_that() {
        let (mut state, _rx) = state_with_output(1000, 800);
        let geometry = Rectangle {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
        };
        let menus = [1, 2].map(wlr::XwaylandSurfaceId::dangling_nth_for_test);
        for menu in menus {
            let entry = OverrideRedirectSurface { geometry };
            state.override_redirect.insert(menu, entry);
        }
        state.or_keyboard_stack = menus.to_vec();
        assert!(!state.layer_over_menus);

        let layer = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(layer, top_panel_entry(30, true));
        state.set_layer_focus(layer);
        assert!(state.layer_over_menus);
        state.remove_override_redirect(menus[1]);
        assert!(state.layer_over_menus, "the menu beneath took the keyboard");
        assert_eq!(state.menu_with_keyboard(), None);
        // It is the last one's again when the layer surface is gone.
        state.layers.remove(&layer);
        assert_eq!(state.menu_with_keyboard(), Some(menus[0]));

        // A window that a submenu turned into comes before it while focused,
        // and gives it back as it goes.
        let geometry = Rectangle {
            x: 0,
            y: 0,
            width: 200,
            height: 100,
        };
        let window = state.window_manager.add_window("x.app", "x", 0, geometry);
        state.window_over_menus = Some(window);
        state.window_manager.focus(window);
        assert_eq!(state.menu_with_keyboard(), None);
        state.window_manager.remove_window(window);
        assert_eq!(state.menu_with_keyboard(), Some(menus[0]));
    }

    /// Review finding #6: a dialog centered over a transient parent that lives
    /// on a different monitor than the pointer must be clamped to the *parent's*
    /// output, not the pointer's — otherwise it is dragged onto the wrong
    /// screen. `center_in_area` clamps to the output the centering `area` sits on.
    #[test]
    fn center_in_area_clamps_to_the_areas_own_output_not_the_fallback() {
        let (mut state, _rx) = state_with_output(1000, 800); // output A: x in 0..1000
        state.create_output(
            1,
            Rectangle {
                x: 1000,
                y: 0,
                width: 1000,
                height: 800,
            },
        ); // output B
        // Parent frame sits on output B; the pointer's usable area (fallback) is A.
        let parent_on_b = Rectangle {
            x: 1200,
            y: 300,
            width: 400,
            height: 300,
        };
        let fallback_a = Rectangle {
            x: 0,
            y: 0,
            width: 1000,
            height: 800,
        };
        let (x, y) = state.center_in_area(parent_on_b, 200, 150, fallback_a);
        // Centered over the parent: x = 1200 + (400-200)/2 = 1300, on output B.
        assert_eq!((x, y), (1300, 375), "dialog centers over its parent on B");
        assert!(
            x >= 1000,
            "the dialog must land on the parent's output B, not the pointer's A"
        );
    }

    /// Review finding #9: a frame whose SSD title bar would sit above the top
    /// of the output (a self-positioning X11 client requesting content at y=0,
    /// so the 28px bar spans y=-28..0) is clamped back on-screen so its only
    /// drag handle and window buttons stay reachable. A frame already fully on
    /// its output is returned unchanged.
    #[test]
    fn clamp_frame_onto_output_pulls_an_offscreen_title_bar_back() {
        let (state, _rx) = state_with_output(1000, 800);
        // Title bar above the top edge -> clamped so y >= output top (0).
        let off_top = Rectangle {
            x: 100,
            y: -28,
            width: 300,
            height: 228,
        };
        let fixed = state.clamp_frame_onto_output(off_top);
        assert_eq!(fixed.y, 0, "the title bar must not sit above the output");
        assert_eq!(
            fixed.x, 100,
            "x was already on-screen and must be left alone"
        );
        assert_eq!(
            (fixed.width, fixed.height),
            (300, 228),
            "size is never changed"
        );
        // Off the right/bottom -> clamped so the frame stays fully on-output.
        let off_corner = Rectangle {
            x: 950,
            y: 790,
            width: 300,
            height: 228,
        };
        let fixed = state.clamp_frame_onto_output(off_corner);
        assert_eq!(
            fixed.x,
            1000 - 300,
            "clamped to keep the right edge on-output"
        );
        assert_eq!(
            fixed.y,
            800 - 228,
            "clamped to keep the bottom edge on-output"
        );
        // A frame already fully on-screen is untouched.
        let on = Rectangle {
            x: 200,
            y: 200,
            width: 300,
            height: 228,
        };
        assert_eq!(state.clamp_frame_onto_output(on), on);
    }

    /// I3: `behavior.snap_enabled` is actually consumed -- with snapping
    /// off, neither the `snap:*` actions nor a drag to an edge snap
    /// anything, and the drag still performs a plain move.
    #[test]
    fn snap_disabled_blocks_actions_and_drag_snapping() {
        let (mut state, _rx) = state_with_output(1000, 800);
        state.config.behavior.snap_enabled = false;
        let geo = Rectangle {
            x: 100,
            y: 100,
            width: 640,
            height: 400,
        };
        let id = state.window_manager.add_window("app", "t", 1, geo);
        state.window_manager.focus(id).unwrap();

        assert_eq!(
            state.apply_action("snap:left"),
            None,
            "the snap action must not fire when snapping is off"
        );
        assert_eq!(state.window_manager.get(id).unwrap().geometry, geo);

        // A drag to the left edge shows no preview and ends as a plain move.
        state
            .handle_pointer(PointerEvent::Press {
                id,
                pointer: (120, 105),
            })
            .unwrap();
        state
            .handle_pointer(PointerEvent::Motion { pointer: (2, 400) })
            .unwrap();
        assert_eq!(
            state.snap_preview, None,
            "no snap preview may be drawn when snapping is off"
        );
        state
            .handle_pointer(PointerEvent::Release { pointer: (2, 400) })
            .unwrap();
        let moved = state.window_manager.get(id).unwrap().geometry;
        assert_eq!(
            (moved.x, moved.y),
            (2 - 20, 400 - 5),
            "the drag still moves the window"
        );
        assert_eq!(
            (moved.width, moved.height),
            (geo.width, geo.height),
            "…without resizing it"
        );
    }

    /// I3 (the other direction): the default config leaves snapping on, so
    /// nothing about the existing behavior changes.
    #[test]
    fn snap_enabled_by_default_still_snaps() {
        let (mut state, _rx) = state_with_output(1000, 800);
        assert!(state.config.behavior.snap_enabled);
        let id = state.window_manager.add_window("app", "t", 1, DEFAULT_GEO);
        state.window_manager.focus(id).unwrap();
        assert_eq!(state.apply_action("snap:left"), Some(()));
        assert_eq!(
            state.window_manager.get(id).unwrap().geometry.width,
            1000 / 2 - 16
        );
    }

    /// I6: after `MoveToWorkspace` the destination has a focused window, so
    /// the *next* action isn't a silent no-op -- and the origin workspace is
    /// left focused on whatever it still has.
    #[test]
    fn move_to_workspace_focuses_the_moved_window_and_reseats_the_origin() {
        let (mut state, _rx) = state_with_output(1000, 800);
        let a = state.window_manager.add_window("a", "a", 1, DEFAULT_GEO);
        let b = state.window_manager.add_window("b", "b", 2, DEFAULT_GEO);
        // `b` is focused (added last) and is the one that moves.
        state
            .handle_command(crate::dbus::DbCommand::MoveToWorkspace(b, 1))
            .unwrap();

        assert_eq!(state.window_manager.active_workspace(), 1);
        assert_eq!(
            state.window_manager.focused_window().map(|w| w.id),
            Some(b),
            "the moved window is focused there"
        );
        // The origin kept a coherent focus rather than a dangling pointer.
        state.switch_workspace(0).unwrap();
        assert_eq!(state.window_manager.focused_window().map(|w| w.id), Some(a));
    }

    /// I6, via the keybinding path: the action that used to leave the
    /// destination unfocused is followed by a `fullscreen` that must act on
    /// the moved window.
    #[test]
    fn action_after_move_to_workspace_is_not_a_noop() {
        let (mut state, _rx) = state_with_output(1000, 800);
        let id = state.window_manager.add_window("app", "t", 1, DEFAULT_GEO);
        state.apply_action("move_to_workspace:2").unwrap();
        assert_eq!(
            state.apply_action("fullscreen"),
            Some(()),
            "the next action must find a focused window"
        );
        assert!(state.window_manager.get(id).unwrap().fullscreen);
    }

    /// I1/I6: switching to a workspace that has windows focuses its MRU
    /// head, so actions work there immediately; switching to an empty one
    /// leaves focus cleanly absent rather than pointing elsewhere.
    #[test]
    fn switch_workspace_focuses_that_workspaces_mru_head() {
        let (mut state, _rx) = state_with_output(1000, 800);
        let a = state.window_manager.add_window("a", "a", 1, DEFAULT_GEO);
        state.switch_workspace(1).unwrap();
        assert!(
            state.window_manager.focused_window().is_none(),
            "workspace 2 is empty"
        );
        assert_eq!(
            state.apply_action("close"),
            None,
            "…so an action there is a clean no-op"
        );
        state.switch_workspace(0).unwrap();
        assert_eq!(state.window_manager.focused_window().map(|w| w.id), Some(a));
    }

    /// I2: every event reaching the D-Bus channel carries the seq its
    /// mutation produced, those seqs strictly increase, and the last one
    /// matches `snapshot().seq` -- which is what lets a subscriber order
    /// signals against a `GetState()` snapshot.
    #[test]
    fn emitted_events_carry_monotonic_seq_matching_the_snapshot() {
        let (mut state, rx) = state_with_output(1000, 800);
        let id = state.window_manager.add_window("app", "t", 1, DEFAULT_GEO);
        state.emit_pending();
        state
            .handle_command(crate::dbus::DbCommand::Fullscreen(id, true))
            .unwrap();
        state
            .handle_command(crate::dbus::DbCommand::SetWorkspace(1))
            .unwrap();

        let events: Vec<SeqEvent> = rx.try_iter().collect();
        assert!(
            events.len() >= 3,
            "expected several events, got {}",
            events.len()
        );
        let seqs: Vec<u64> = events.iter().map(|e| e.seq).collect();
        assert!(
            seqs.windows(2).all(|w| w[1] > w[0]),
            "seqs must strictly increase: {seqs:?}"
        );
        assert_eq!(*seqs.last().unwrap(), state.window_manager.snapshot().seq);
        assert!(
            seqs[0] > 0,
            "seq 0 means 'nothing has happened yet' and must never be emitted"
        );
    }

    /// I2: the reload path used to bypass the counter entirely (its events
    /// went out through a separate queue with no seq of their own).
    #[test]
    fn reloaded_config_events_carry_seq_and_never_regress() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.window_manager.add_window("a", "a", 1, DEFAULT_GEO);
        state.emit_pending();
        let before = state.window_manager.snapshot().seq;
        let drained: Vec<SeqEvent> = rx.try_iter().collect();
        assert!(drained.iter().all(|e| e.seq <= before));

        state.apply_reloaded_config(icedtea_registry_schema::default_config());
        let events: Vec<SeqEvent> = rx.try_iter().collect();
        assert!(!events.is_empty());
        assert!(
            events.iter().all(|e| e.seq > before),
            "reload events must advance past the pre-reload high-water mark"
        );
        let seqs: Vec<u64> = events.iter().map(|e| e.seq).collect();
        assert!(
            seqs.windows(2).all(|w| w[1] > w[0]),
            "seqs must strictly increase: {seqs:?}"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e.event, Event::ConfigReloaded(_)))
        );
    }

    /// C1: closing a model window with no backing client surface still
    /// removes it synchronously (there is no client to send `close` to and
    /// no destroy will ever arrive), and focus lands somewhere sensible.
    #[test]
    fn request_close_without_a_surface_removes_and_reseats_focus() {
        let (mut state, _rx) = state_with_output(1000, 800);
        let a = state.window_manager.add_window("a", "a", 1, DEFAULT_GEO);
        let b = state.window_manager.add_window("b", "b", 2, DEFAULT_GEO);
        state.request_close(b);
        assert!(state.window_manager.get(b).is_none());
        assert_eq!(
            state.window_manager.focused_window().map(|w| w.id),
            Some(a),
            "focus must not dangle after a close"
        );
    }

    /// C1: closing must not leave restore points behind for an id that can
    /// never come back.
    #[test]
    fn closing_clears_saved_geometry_slots() {
        let (mut state, _rx) = state_with_output(1000, 800);
        let id = state.window_manager.add_window("app", "t", 1, DEFAULT_GEO);
        state.window_manager.focus(id).unwrap();
        state.snap(id, SnapZone::Left).unwrap();
        state.set_maximized_target(id, true).unwrap();
        state.set_fullscreen_target(id, true).unwrap();
        assert!(state.floating.contains_key(&id));
        state.request_close(id);
        assert!(!state.floating.contains_key(&id));
        assert!(!state.fullscreen_saved_geometry.contains_key(&id));
    }

    /// C1 (`resize_request`'s model half): an interactive resize driven by
    /// the pointer path updates the model geometry as it goes and commits
    /// the final one on release.
    #[test]
    fn interactive_resize_updates_geometry_and_ends_on_release() {
        let (mut state, _rx) = state_with_output(1000, 800);
        let geo = Rectangle {
            x: 100,
            y: 100,
            width: 400,
            height: 300,
        };
        let id = state.window_manager.add_window("app", "t", 1, geo);
        state.resize.begin(
            id,
            input::ResizeEdges {
                bottom: true,
                right: true,
                ..Default::default()
            },
            geo,
            (500, 400),
        );

        state
            .handle_pointer(PointerEvent::Motion {
                pointer: (560, 430),
            })
            .unwrap();
        assert_eq!(
            state.window_manager.get(id).unwrap().geometry,
            Rectangle {
                x: 100,
                y: 100,
                width: 460,
                height: 330
            }
        );

        state
            .handle_pointer(PointerEvent::Release {
                pointer: (600, 500),
            })
            .unwrap();
        assert_eq!(
            state.window_manager.get(id).unwrap().geometry,
            Rectangle {
                x: 100,
                y: 100,
                width: 500,
                height: 400
            }
        );
        assert!(
            state.resize.window_id().is_none(),
            "the resize ended on release"
        );
        // A later motion with no resize and no drag is a clean no-op.
        assert_eq!(
            state.handle_pointer(PointerEvent::Motion {
                pointer: (700, 700)
            }),
            None
        );
    }

    /// M2: `State::new` accepts an arbitrary `Config`, including one with no
    /// workspace names -- that must not leave a reachable index panic.
    #[test]
    fn state_with_no_configured_workspaces_does_not_panic() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut cfg = default_config();
        cfg.workspace_names = vec![];
        let mut state = State::new(cfg, tx);
        let id = state.window_manager.add_window("app", "t", 1, DEFAULT_GEO);
        assert_eq!(state.window_manager.workspace_info().len(), 1);
        assert_eq!(
            state.window_manager.focused_window().map(|w| w.id),
            Some(id)
        );
    }

    // --- Re-review fix round: New-1 / New-2 / New-3 ---
    //
    // These cover the *model* half of the focus-sync work plus the fact that
    // every focus path now runs `sync_focus_change`/`sync_seat_focus` without
    // panicking. The Wayland half proper -- that the losing window's client
    // is staged `Activated = false`, that the successor's client is staged
    // `Activated = true`, and that `wayland.keyboard_focus(Some(id))` is
    // called -- is **not** observable here: no window in this module's
    // tests is ever bound to a toplevel (`state.wayland.is_backed` is false
    // for all of them), so `sync_window_to_scene` short-circuits before
    // touching client state and `wayland.keyboard_focus` (a no-op in this
    // commit regardless) never fires. See the fix report for the
    // manual-trace argument that stands in for those.

    /// New-2: the successor `forget_window` picks is reconciled, not just
    /// chosen -- and the model never ends up with a dangling focus pointer.
    #[test]
    fn closing_the_focused_window_reconciles_the_mru_successor() {
        let (mut state, _rx) = state_with_output(1000, 800);
        let a = state.window_manager.add_window("a", "a", 1, DEFAULT_GEO);
        let b = state.window_manager.add_window("b", "b", 2, DEFAULT_GEO);
        assert_eq!(state.focused_id(), Some(b));

        state.request_close(b);
        assert_eq!(
            state.focused_id(),
            Some(a),
            "the successor is focused, not left dangling"
        );
        assert!(state.window_manager.get(a).unwrap().focused);
    }

    /// New-2/New-3: with no successor left there is nothing to activate, and
    /// the model's focus pointer ends up cleared rather than pointing at the
    /// destroyed window.
    #[test]
    fn closing_the_last_window_leaves_nothing_focused_and_clears_the_seat() {
        let (mut state, _rx) = state_with_output(1000, 800);
        let id = state.window_manager.add_window("a", "a", 1, DEFAULT_GEO);
        state.request_close(id);
        assert_eq!(state.focused_id(), None);
    }

    /// New-1: a focus change reports the window that *lost* focus as
    /// unfocused in the model, which is the state `sync_focus_change` then
    /// pushes to that window's client as `Activated = false`.
    #[test]
    fn click_to_focus_unfocuses_the_previous_window() {
        let (mut state, _rx) = state_with_output(1000, 800);
        let a = state.window_manager.add_window("a", "a", 1, DEFAULT_GEO);
        let b = state.window_manager.add_window("b", "b", 2, DEFAULT_GEO);
        assert!(state.window_manager.get(b).unwrap().focused);

        state.handle_pointer(PointerEvent::Press {
            id: a,
            pointer: (5, 5),
        });
        assert!(state.window_manager.get(a).unwrap().focused);
        assert!(
            !state.window_manager.get(b).unwrap().focused,
            "the old focus is dropped"
        );
    }

    /// New-3: switching to an empty workspace leaves nothing focused, and
    /// `sync_scene`'s trailing `sync_seat_focus` runs even though the
    /// per-window loop has nothing visible to say about it.
    #[test]
    fn switching_to_an_empty_workspace_clears_focus_and_the_seat() {
        let (mut state, _rx) = state_with_output(1000, 800);
        let id = state.window_manager.add_window("a", "a", 1, DEFAULT_GEO);
        assert_eq!(state.focused_id(), Some(id));

        state.switch_workspace(1).unwrap();
        assert_eq!(state.focused_id(), None, "workspace 2 is empty");

        // And switching back re-focuses the workspace's MRU head.
        state.switch_workspace(0).unwrap();
        assert_eq!(state.focused_id(), Some(id));
    }

    /// New-3: minimizing the focused window hands focus on when there is a
    /// successor, and leaves nothing focused when there isn't.
    #[test]
    fn minimizing_the_focused_window_moves_focus_on() {
        let (mut state, _rx) = state_with_output(1000, 800);
        let a = state.window_manager.add_window("a", "a", 1, DEFAULT_GEO);
        let b = state.window_manager.add_window("b", "b", 2, DEFAULT_GEO);

        state.apply_decoration_action(b, crate::decoration::DecorationAction::Minimize);
        assert!(state.window_manager.get(b).unwrap().minimized);
        assert_eq!(state.focused_id(), Some(a));

        state.apply_decoration_action(a, crate::decoration::DecorationAction::Minimize);
        // Task 6: with no successor, `refocus_after_hide` clears the focus
        // pointer outright rather than leaving it on the now-hidden `a` --
        // the model itself must never report a hidden window as focused, not
        // just have the seat mask it via `sync_seat_focus`'s `is_visible_id`
        // filter.
        assert_eq!(state.focused_id(), None);
        assert!(!state.window_manager.is_visible_id(a));
    }

    /// Task 6: `DbCommand::Minimize` (`set_minimized_and_reconcile`) must
    /// resolve the minimized window's *own* workspace, not whichever one is
    /// currently active -- `focused_id()` only ever reflects the active
    /// workspace, so minimizing a focused window on an inactive one used to
    /// skip the refocus branch entirely and could leave that workspace's
    /// pointer stale once something did populate it.
    #[test]
    fn minimizing_the_focused_window_on_an_inactive_workspace_leaves_no_stale_focus() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        // Make `a` workspace 2's *genuinely* focused window via the real
        // focus path (`add_window` focuses on the currently-active
        // workspace), not a raw `set_workspace` -- that unconditionally
        // clears `.focused` and never sets the destination's pointer, so a
        // test built on it would pass even with the old, unfixed guard.
        state.window_manager.set_active_workspace(2);
        let a = state.window_manager.add_window(
            "a",
            "a",
            1,
            Rectangle {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            },
        );
        assert_eq!(state.window_manager.focused_window().map(|w| w.id), Some(a));
        assert!(state.window_manager.get(a).unwrap().focused);
        // Switch away to ws 1 (now inactive workspace 2 still points at `a`),
        // minimize `a`, then switch back.
        state.window_manager.set_active_workspace(1);
        state.set_minimized_and_reconcile(a, true);
        state.window_manager.set_active_workspace(2);
        assert!(
            state.window_manager.focused_window().is_none()
                || state
                    .window_manager
                    .focused_window()
                    .map(|w| !w.minimized)
                    .unwrap_or(true),
            "a minimized window must not remain the workspace's focus"
        );
        assert!(
            !state.window_manager.get(a).unwrap().focused,
            "the hidden window's own focused flag must clear too"
        );
    }

    /// New-4: the inset the sync path applies is the shared
    /// `decoration::content_rect`, keyed off the same `has_ssd` predicate the
    /// renderer uses -- so a decorated window's client is configured a title
    /// bar shorter and a title bar lower, and a CSD one is left alone.
    /// (`sync_window_to_scene` itself can't be observed without a real
    /// toplevel; this pins the geometry contract it consumes.)
    #[test]
    fn ssd_inset_applies_to_decorated_windows_only() {
        use crate::decoration::{TITLE_BAR_HEIGHT, content_rect, has_ssd};
        let (mut state, _rx) = state_with_output(1000, 800);
        let geo = Rectangle {
            x: 10,
            y: 20,
            width: 400,
            height: 300,
        };
        let ssd = state
            .window_manager
            .add_window("org.example.Ssd", "t", 1, geo);
        let csd = state.window_manager.add_window("org.gtk.Csd", "t", 2, geo);

        let w = state.window_manager.get(ssd).unwrap();
        assert!(has_ssd(
            &w.app_id,
            w.client_decorations_requested,
            w.fullscreen
        ));
        assert_eq!(
            content_rect(w.geometry, true),
            Rectangle {
                x: 10,
                y: 20 + TITLE_BAR_HEIGHT,
                width: 400,
                height: 300 - TITLE_BAR_HEIGHT
            }
        );

        let w = state.window_manager.get(csd).unwrap();
        assert!(!has_ssd(
            &w.app_id,
            w.client_decorations_requested,
            w.fullscreen
        ));
        assert_eq!(
            content_rect(w.geometry, false),
            geo,
            "CSD windows are untouched"
        );

        // Fullscreen drops the strip, so the client gets the whole output.
        state.set_fullscreen_target(ssd, true).unwrap();
        let w = state.window_manager.get(ssd).unwrap();
        assert!(!has_ssd(
            &w.app_id,
            w.client_decorations_requested,
            w.fullscreen
        ));
        assert_eq!(content_rect(w.geometry, false), w.geometry);
    }

    /// Direct `SeatHandler::key` coverage, previously impossible (the M1
    /// gap): `wlr::KeyEvent::for_test` builds a synthetic press with no live
    /// keyboard behind it.
    ///
    /// `wlr::Modifiers` has no public constructor with flags set (only the
    /// `logo()`/`ctrl()`/`alt()`/`shift()` accessors), so this can't drive
    /// the default `quit` binding (super+shift+q) directly -- the fallback
    /// the task 3 brief calls for is a modifier-free binding inserted into
    /// the config before `State::new`, exercised with `Modifiers::default()`.
    /// `apply_action` dispatches on the keybindings map's own key as the
    /// action name (see its `match base` arms), so the override keeps the
    /// name `"quit"` and only replaces the combo -- a differently-named
    /// entry would never reach the `"quit"` arm at all.
    #[test]
    fn seat_key_matches_a_binding_and_consumes_the_event() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut config = default_config();
        config.keybindings.insert(
            "quit".into(),
            icedtea_registry_schema::KeyCombo {
                modifiers: vec![],
                key: "KEY_F12".into(),
            },
        );
        let mut state = State::new(config, tx);
        let keysym = crate::input::key_name_to_keysym("KEY_F12");
        let ev = wlr::KeyEvent::for_test(keysym, wlr::Modifiers::default(), true, 1);

        let consumed = wlr::SeatHandler::key(&mut state, &ev);

        assert!(consumed, "a bound combo must be consumed, not forwarded");
        assert!(state.quitting, "the quit action must have run");
    }

    #[test]
    fn seat_key_without_a_binding_is_forwarded() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let ev = wlr::KeyEvent::for_test(0x61 /* 'a' */, wlr::Modifiers::default(), true, 1);
        assert!(!wlr::SeatHandler::key(&mut state, &ev));
    }

    #[test]
    fn wallpaper_nodes_track_outputs() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([9, 9, 9, 255]));
        state.wallpaper.set_decoded(Some(img));
        state.sync_wallpaper_nodes();
        // No runtime: node creation returns None, so the map stays empty --
        // the assertion here is that the call is a clean no-op without a
        // runtime.
        assert!(state.wallpaper_nodes.is_empty());
    }

    /// Task 10: `ToplevelHandler::request_maximize`'s model half --
    /// `reconcile_maximized` actually mutates the model, and reports whether
    /// it did so the dispatch layer knows when a bare configure is enough.
    #[test]
    fn a_client_maximize_request_reaches_the_model() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let id = state.window_manager.add_window(
            "app",
            "t",
            1,
            Rectangle {
                x: 10,
                y: 10,
                width: 200,
                height: 100,
            },
        );
        let key = crate::wayland::ToplevelKey::for_test(1);
        state.wayland.bind(id, key);
        assert!(state.reconcile_maximized(key, true), "model must change");
        assert!(state.window_manager.get(id).expect("window").maximized);
        assert!(
            !state.reconcile_maximized(key, true),
            "idempotent request must report no change"
        );
    }

    /// Task 10 (Deviation 8): a move request that arrives with no button
    /// held must not start a grab -- the crate deliberately forwards no
    /// seat/serial with `request_move`, so the compositor enforces its own
    /// pointer-pressed policy instead of trusting the client's claim.
    #[test]
    fn a_move_request_without_a_pressed_pointer_is_ignored() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let id = state.window_manager.add_window(
            "app",
            "t",
            1,
            Rectangle {
                x: 0,
                y: 0,
                width: 100,
                height: 100,
            },
        );
        state.pointer_pressed = false;
        state.begin_client_move(id);
        assert!(
            state.drag.window_id().is_none(),
            "no grab without a pressed pointer"
        );
    }

    /// Review fix (task 10): `pointer_pressed` is a single scalar tracking
    /// "the left button is held", not a per-button set -- every button's
    /// `pressed` value used to overwrite it unconditionally, so a
    /// right-button press or release interleaved with a held left button
    /// spuriously set or cleared the flag `begin_client_move`/
    /// `begin_client_resize` gate on. Gating the assignment on `BTN_LEFT`
    /// fixes it: a right press/release while the left button stays down
    /// must leave `pointer_pressed` (and so a move grab) untouched.
    #[test]
    fn a_right_click_does_not_disturb_a_held_left_button() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        const BTN_LEFT: u32 = 0x110;
        const BTN_RIGHT: u32 = 0x111;

        wlr::SeatHandler::pointer_button(&mut state, 0.0, 0.0, BTN_LEFT, true, 0);
        assert!(
            state.pointer_pressed,
            "a left press must set pointer_pressed"
        );

        wlr::SeatHandler::pointer_button(&mut state, 0.0, 0.0, BTN_RIGHT, true, 0);
        assert!(
            state.pointer_pressed,
            "a right press must not clear a held left button"
        );

        wlr::SeatHandler::pointer_button(&mut state, 0.0, 0.0, BTN_RIGHT, false, 0);
        assert!(
            state.pointer_pressed,
            "a right release must not clear a held left button"
        );
    }

    /// Counterpart: a lone right-click (no left button ever pressed) must
    /// never set `pointer_pressed`, so a `request_move` that happens to
    /// arrive during it is still ignored.
    #[test]
    fn a_lone_right_click_leaves_pointer_pressed_false() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let id = state.window_manager.add_window(
            "app",
            "t",
            1,
            Rectangle {
                x: 0,
                y: 0,
                width: 100,
                height: 100,
            },
        );
        const BTN_RIGHT: u32 = 0x111;

        wlr::SeatHandler::pointer_button(&mut state, 0.0, 0.0, BTN_RIGHT, true, 0);
        assert!(
            !state.pointer_pressed,
            "a lone right press must not set pointer_pressed"
        );

        state.begin_client_move(id);
        assert!(
            state.drag.window_id().is_none(),
            "request_move must be ignored without a held left button"
        );
    }

    // --- Task 13: full server-side decorations ---

    /// A left press on the rightmost `BUTTON_WIDTH` of a title bar is a
    /// close, all the way through the library's own seat entry point --
    /// `hit_test` maps it to `DecorationAction::Close`, which takes
    /// `request_close`'s path like every other close in this file.
    ///
    /// Deliberately *not* bound to a toplevel: `Wayland::close` reports
    /// `true` for a bound window (wait for the client's destroy) and `false`
    /// for an unbacked one (remove the row now), and only the second is
    /// observable without a live client, so this asserts the row is gone.
    #[test]
    fn a_titlebar_close_click_routes_to_request_close() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let id = state.window_manager.add_window(
            "plain.app",
            "t",
            1,
            Rectangle {
                x: 100,
                y: 100,
                width: 300,
                height: 200,
            },
        );
        let frame = state.window_manager.get(id).expect("w").geometry;
        let bar = crate::decoration::title_bar_rect(frame);
        // The close button is the rightmost of the three (`button_rects`
        // orders them minimize, maximize, close).
        let click = (bar.x + bar.width - 5, bar.y + 5);

        wlr::SeatHandler::pointer_button(
            &mut state,
            click.0 as f64,
            click.1 as f64,
            0x110,
            true,
            1,
        );

        assert!(
            state.window_manager.get(id).is_none(),
            "close button must close"
        );
        assert!(
            rx.try_iter()
                .any(|e| matches!(e.event, icedtea_contract::Event::WindowClosed { .. })),
            "the close must have been announced"
        );
    }

    /// The middle button is maximize and the leftmost is minimize -- the
    /// same three model command paths D-Bus drives, reached by pointer.
    #[test]
    fn titlebar_buttons_hit_the_models_own_command_paths() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let id = state.window_manager.add_window(
            "plain.app",
            "t",
            1,
            Rectangle {
                x: 100,
                y: 100,
                width: 300,
                height: 200,
            },
        );
        let frame = state.window_manager.get(id).expect("w").geometry;
        let rects = crate::decoration::button_rects(frame);

        let maximize = (rects[1].x + 5, rects[1].y + 5);
        wlr::SeatHandler::pointer_button(
            &mut state,
            maximize.0 as f64,
            maximize.1 as f64,
            0x110,
            true,
            1,
        );
        assert!(
            state.window_manager.get(id).expect("w").maximized,
            "middle button maximizes"
        );

        let minimize = (rects[0].x + 5, rects[0].y + 5);
        // The window is maximized now, so its frame moved; re-derive.
        let frame = state.window_manager.get(id).expect("w").geometry;
        let minimize = if crate::decoration::button_rects(frame)[0].contains(minimize.0, minimize.1)
        {
            minimize
        } else {
            let r = crate::decoration::button_rects(frame)[0];
            (r.x + 5, r.y + 5)
        };
        wlr::SeatHandler::pointer_button(
            &mut state,
            minimize.0 as f64,
            minimize.1 as f64,
            0x110,
            true,
            1,
        );
        assert!(
            state.window_manager.get(id).expect("w").minimized,
            "left button minimizes"
        );
    }

    /// The negotiation's model half: a client asking to draw its own
    /// decorations is recorded as such, which is what `has_ssd` then reads.
    #[test]
    fn decoration_mode_request_updates_the_model_preference() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let id = state.window_manager.add_window(
            "app",
            "t",
            1,
            Rectangle {
                x: 0,
                y: 0,
                width: 100,
                height: 100,
            },
        );
        let key = crate::wayland::ToplevelKey::for_test(1);
        state.wayland.bind(id, key);

        wlr::ToplevelHandler::request_decoration_mode(
            &mut state,
            key.0,
            Some(wlr::DecorationMode::ClientSide),
        );
        assert_eq!(
            state
                .window_manager
                .get(id)
                .expect("w")
                .client_decorations_requested,
            Some(true)
        );

        wlr::ToplevelHandler::request_decoration_mode(
            &mut state,
            key.0,
            Some(wlr::DecorationMode::ServerSide),
        );
        assert_eq!(
            state
                .window_manager
                .get(id)
                .expect("w")
                .client_decorations_requested,
            Some(false)
        );

        wlr::ToplevelHandler::request_decoration_mode(&mut state, key.0, None);
        assert_eq!(
            state
                .window_manager
                .get(id)
                .expect("w")
                .client_decorations_requested,
            None
        );
    }

    /// The ordering that actually happens on the wire: the client states its
    /// preference before its initial commit, so there is no model window to
    /// record it against yet. It must not be lost -- `new_toplevel` collects
    /// it when the window is finally mapped.
    #[test]
    fn a_preference_stated_before_mapping_survives_until_the_window_exists() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let key = crate::wayland::ToplevelKey::for_test(9);

        wlr::ToplevelHandler::request_decoration_mode(
            &mut state,
            key.0,
            Some(wlr::DecorationMode::ClientSide),
        );
        assert!(
            state.window_manager.windows().next().is_none(),
            "nothing is mapped yet"
        );

        state.new_toplevel(key, "plain.app", "t", 1);
        let id = state.wayland.window_for(key).expect("bound at map");
        assert_eq!(
            state
                .window_manager
                .get(id)
                .expect("w")
                .client_decorations_requested,
            Some(true),
            "the pre-map preference must reach the model"
        );
        assert!(
            !crate::decoration::has_ssd("plain.app", Some(true), false),
            "and must suppress the band"
        );
    }

    /// A toplevel that dies before mapping takes its parked preference with
    /// it, rather than leaving an entry nothing will ever collect.
    #[test]
    fn a_preference_parked_for_a_toplevel_that_never_maps_is_dropped() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let key = crate::wayland::ToplevelKey::for_test(11);

        wlr::ToplevelHandler::request_decoration_mode(
            &mut state,
            key.0,
            Some(wlr::DecorationMode::ClientSide),
        );
        assert_eq!(state.pending_decorations.len(), 1);
        state.forget_toplevel(key);
        assert!(
            state.pending_decorations.is_empty(),
            "an unmapped toplevel's preference must not leak"
        );
    }

    /// The title raster is memoized on `(title, width, resolved color)`: the
    /// same window synced twice shapes once and keeps one generation, and a
    /// retitle both re-shapes and advances the generation (which is what
    /// makes the seam re-upload).
    #[test]
    fn title_rasters_are_memoized_and_invalidated_by_a_retitle() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let id = state.window_manager.add_window(
            "plain.app",
            "first",
            1,
            Rectangle {
                x: 0,
                y: 0,
                width: 400,
                height: 300,
            },
        );
        let bar =
            crate::decoration::title_bar_rect(state.window_manager.get(id).expect("w").geometry);
        let entry = |state: &State| {
            let e = state.title_rasters.get(&id).expect("cached");
            (e.generation, e.pixels.clone())
        };

        state.ensure_title_raster(id, "first".into(), bar, true);
        assert_eq!(state.title_rasters.len(), 1, "the raster must be cached");
        let first = entry(&state);

        state.ensure_title_raster(id, "first".into(), bar, true);
        assert_eq!(
            entry(&state),
            first,
            "an unchanged title must not re-shape or re-generation"
        );

        state.ensure_title_raster(id, "second".into(), bar, true);
        let renamed = entry(&state);
        assert_eq!(
            state.title_rasters.len(),
            1,
            "one entry per window, replaced not appended"
        );
        assert_ne!(
            renamed.1, first.1,
            "a retitle must produce different pixels"
        );
        assert!(renamed.0 > first.0, "a retitle must advance the generation");

        // Losing focus changes the resolved color, so it invalidates too.
        state.ensure_title_raster(id, "second".into(), bar, false);
        let unfocused = entry(&state);
        assert!(unfocused.0 > renamed.0, "a focus change must re-shape");
        assert_ne!(unfocused.1, renamed.1, "unfocused text is dimmer");

        state.forget_window(id);
        assert!(
            state.title_rasters.is_empty(),
            "a closed window's raster must not outlive it"
        );
    }

    /// M3: the cache key carries the resolved foreground color, so a palette
    /// change invalidates a raster even for an otherwise identical title on
    /// an otherwise identical window.
    #[test]
    fn a_palette_change_invalidates_a_cached_title_raster() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let id = state.window_manager.add_window(
            "plain.app",
            "same",
            1,
            Rectangle {
                x: 0,
                y: 0,
                width: 400,
                height: 300,
            },
        );
        let bar =
            crate::decoration::title_bar_rect(state.window_manager.get(id).expect("w").geometry);

        state.ensure_title_raster(id, "same".into(), bar, true);
        let before = state.title_rasters.get(&id).expect("cached").pixels.clone();

        // Repaint the palette directly (rather than through `apply_config`,
        // which now preserves windows and would need a full appearance
        // resync to reach here) to isolate the raster cache's color key.
        state.config.appearance.palette.foreground = "#ff0000".into();
        state.ensure_title_raster(id, "same".into(), bar, true);
        let after = state.title_rasters.get(&id).expect("cached").pixels.clone();

        assert_ne!(
            before, after,
            "a repainted palette must not serve stale-colored text"
        );
    }

    const SQUARE: &str = "<svg xmlns='http://www.w3.org/2000/svg' width='16' height='16'>\
        <path fill='#222222' d='M0 0H16V16H0Z'/></svg>";

    /// Title icons from a theme written into `dir`: the four window symbols,
    /// each a full square, and `app-icon`, which `plain.app`'s entry names.
    fn icons_in(dir: &std::path::Path) -> crate::icons::TitleIcons {
        let apps = dir.join("T/scalable/apps");
        std::fs::create_dir_all(&apps).expect("a theme dir");
        std::fs::write(
            dir.join("T/index.theme"),
            "[Icon Theme]\nName=T\nDirectories=scalable/apps\n\n\
             [scalable/apps]\nSize=16\nMinSize=1\nMaxSize=512\nType=Scalable\n",
        )
        .expect("write the index");
        for name in [
            "window-minimize-symbolic",
            "window-maximize-symbolic",
            "window-restore-symbolic",
            "window-close-symbolic",
            "app-icon",
        ] {
            std::fs::write(apps.join(format!("{name}.svg")), SQUARE).expect("write an icon");
        }
        std::fs::write(
            dir.join("plain.app.desktop"),
            "[Desktop Entry]\nName=Plain\nIcon=app-icon\n",
        )
        .expect("write the entry");
        let dir = dir.to_path_buf();
        crate::icons::TitleIcons::new(std::sync::Arc::new(move || {
            icedtea_icons::desktop::AppIcons::new(
                vec![dir.clone()],
                icedtea_icons::IconTheme::with_name_and_roots("T", vec![dir.clone()]),
            )
        }))
    }

    /// Draw a title and the button symbols with the icons they asked for in.
    fn draw_with_icons(state: &mut State, draw: impl Fn(&mut State)) {
        draw(state);
        state.title_icons.settle();
        draw(state);
    }

    /// One pixel of a `width` px wide raster.
    fn raster_px(pixels: &[u8], width: i32, x: i32, y: i32) -> [u8; 4] {
        let at = ((y * width + x) * 4) as usize;
        pixels[at..at + 4].try_into().expect("four channels")
    }

    /// The app icon is 16px, 8px from the left, and the text starts after it.
    // Mutation check: keep `pad_x` at `TITLE_PAD_X` and the gap column has
    // text in it.
    #[test]
    fn the_title_follows_the_app_icon() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.title_icons = icons_in(dir.path());
        let geometry = Rectangle {
            x: 0,
            y: 0,
            width: 400,
            height: 300,
        };
        let id = state
            .window_manager
            .add_window("plain.app", "MMMM", 1, geometry);
        let bar = crate::decoration::title_bar_rect(geometry);
        draw_with_icons(&mut state, |state| {
            state.ensure_title_raster(id, "MMMM".into(), bar, true);
        });
        let (w, h, px) = state.title_rasters[&id].pixels.clone().expect("pixels");
        let inked = |x: i32| (0..h).any(|y| raster_px(&px, w, x, y)[3] != 0);
        assert!((0..8).all(|x| !inked(x)), "8px clear of the edge");
        assert!((8..24).all(inked), "then the 16px icon");
        assert!((24..32).all(|x| !inked(x)), "8px between icon and text");
        assert!((32..50).any(inked), "then the text");
        assert_eq!(raster_px(&px, w, 8, (h - 16) / 2 - 1)[3], 0, "centered");
        assert_ne!(raster_px(&px, w, 8, (h - 16) / 2)[3], 0);

        state.ensure_title_raster(id, String::new(), bar, true);
        assert!(
            state.title_rasters[&id].pixels.is_some(),
            "an untitled window keeps its icon"
        );
    }

    /// The buttons show the theme's symbols in the title's text color, once
    /// each; a maximized window's middle button is restore.
    // Mutation check: ignore `maximized` in `button_icons`, or drop the early
    // `continue`, or do it whatever icon the entry has, and an assertion
    // fails.
    #[test]
    fn button_symbols_are_memoized_and_a_maximized_window_shows_restore() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.title_icons = icons_in(dir.path());
        let fg = [0x20, 0x40, 0x60, 0xff];
        let names = |state: &State| {
            let mut names: Vec<_> = state.button_glyph_cache.keys().map(|k| k.0).collect();
            names.sort_unstable();
            names
        };
        // Until the theme has been read, there are the font's.
        state.ensure_button_glyphs(40, 28, [fg; 3], false);
        assert!(
            state
                .button_glyph_cache
                .values()
                .all(|e| e.pixels.is_some())
        );
        draw_with_icons(&mut state, |state| {
            state.ensure_button_glyphs(40, 28, [fg; 3], false);
        });
        assert_eq!(
            names(&state),
            [
                "window-close-symbolic",
                "window-maximize-symbolic",
                "window-minimize-symbolic"
            ]
        );
        let close = ("window-close-symbolic", 40, 28, fg);
        let first = state.button_glyph_cache[&close].generation;
        let px = state.button_glyph_cache[&close]
            .pixels
            .clone()
            .expect("pixels");
        assert_eq!(raster_px(&px, 40, 20, 14), fg, "recolored, centered");
        assert_eq!(raster_px(&px, 40, 11, 14)[3], 0);
        assert_eq!(raster_px(&px, 40, 12, 14), fg);

        state.ensure_button_glyphs(40, 28, [fg; 3], true);
        assert!(names(&state).contains(&"window-restore-symbolic"));
        assert_eq!(
            state.button_glyph_cache[&close].generation, first,
            "an unchanged symbol is not drawn again"
        );

        let dim = [0x20, 0x40, 0x60, 0x80];
        draw_with_icons(&mut state, |state| {
            state.ensure_button_glyphs(40, 28, [dim; 3], false);
        });
        let px = state.button_glyph_cache[&("window-close-symbolic", 40, 28, dim)]
            .pixels
            .clone()
            .expect("pixels");
        assert_eq!(
            raster_px(&px, 40, 20, 14),
            [0x10, 0x20, 0x30, 0x80],
            "an unfocused window's symbols are dimmed, premultiplied"
        );
    }

    /// An answer concerns the title bars that show something else, and no
    /// others.
    // Mutation check: drop either half of `title_bar_is_stale`, or have it
    // say yes to all, and an assertion fails.
    #[test]
    fn an_answer_redraws_only_what_it_changes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.title_icons = icons_in(dir.path());
        let geometry = Rectangle {
            x: 0,
            y: 0,
            width: 400,
            height: 300,
        };
        let bar = crate::decoration::title_bar_rect(geometry);
        let (width, height) = button_cell(bar);
        let windows = &mut state.window_manager;
        let named = windows.add_window("plain.app", "a", 1, geometry);
        let unknown = windows.add_window("no.such.app", "b", 1, geometry);
        let draw = |state: &mut State, id: WindowId| {
            let focused = state.window_manager.get(id).expect("a window").focused;
            let fg = state.button_fg(id, focused);
            state.ensure_title_raster(id, "t".into(), bar, focused);
            state.ensure_button_glyphs(width, height, fg, false);
        };
        let stale = |state: &mut State| [named, unknown].map(|id| state.title_bar_is_stale(id));
        assert_eq!(stale(&mut state), [false; 2], "never drawn");
        draw(&mut state, named);
        draw(&mut state, unknown);
        assert_eq!(stale(&mut state), [false; 2], "nothing has come");

        state.title_icons.settle();
        assert_eq!(stale(&mut state), [true; 2], "the symbols have");
        draw(&mut state, unknown);
        state.title_icons.settle();
        draw(&mut state, unknown);
        for focused in [true, false] {
            let fg = state.button_fg(named, focused);
            state.ensure_button_glyphs(width, height, fg, false);
        }
        assert_eq!(stale(&mut state), [true, false], "and one app's icon");
        draw(&mut state, named);
        state.title_icons.settle();
        assert_eq!(stale(&mut state), [false; 2]);

        state.button_glyph_cache.clear();
        assert_eq!(stale(&mut state), [true; 2], "the symbols alone");
    }

    /// Without the theme's symbols the buttons fall back to font glyphs, and
    /// the title has no icon and no gap for one.
    #[test]
    fn a_missing_icon_theme_falls_back_to_glyphs() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.title_icons = crate::icons::TitleIcons::new(std::sync::Arc::new(|| {
            icedtea_icons::desktop::AppIcons::new(
                vec![],
                icedtea_icons::IconTheme::with_name_and_roots("none", vec![]),
            )
        }));
        draw_with_icons(&mut state, |state| {
            state.ensure_button_glyphs(40, 28, [[255; 4]; 3], false);
        });
        assert_eq!(state.button_glyph_cache.len(), 3);
        assert!(
            state
                .button_glyph_cache
                .values()
                .all(|entry| entry.pixels.is_some())
        );
    }

    /// A palette reload reads the icon theme again; any other reload keeps
    /// what is drawn.
    // Mutation check: drop the `refresh` from `apply_config` and the title
    // keeps the old icon.
    #[test]
    fn a_palette_reload_redraws_the_icons() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.title_icons = icons_in(dir.path());
        let geometry = Rectangle {
            x: 0,
            y: 0,
            width: 400,
            height: 300,
        };
        let id = state
            .window_manager
            .add_window("plain.app", "title", 1, geometry);
        let bar = crate::decoration::title_bar_rect(geometry);
        draw_with_icons(&mut state, |state| {
            state.ensure_title_raster(id, "title".into(), bar, true);
            state.ensure_button_glyphs(40, 28, [[255; 4]; 3], false);
        });
        let before = state.title_rasters[&id].pixels.clone();
        let generation = state.title_rasters[&id].generation;

        // Same palette, new icon on disk: nothing is redrawn.
        std::fs::write(
            dir.path().join("T/scalable/apps/app-icon.svg"),
            SQUARE.replace("#222222", "#ff0000"),
        )
        .expect("rewrite the icon");
        let _ = state.apply_config(default_config());
        state.ensure_title_raster(id, "title".into(), bar, true);
        assert_eq!(state.title_rasters[&id].generation, generation);
        assert_eq!(state.button_glyph_cache.len(), 3);

        // Only the background changes, so the text color alone would not
        // have invalidated anything.
        let mut cfg = default_config();
        cfg.appearance.palette.background = "#010203".into();
        let _ = state.apply_config(cfg);
        assert!(state.button_glyph_cache.is_empty());
        draw_with_icons(&mut state, |state| {
            state.ensure_title_raster(id, "title".into(), bar, true);
        });
        assert_ne!(state.title_rasters[&id].pixels, before, "the new icon");

        // What the app calls its icon is read again too.
        std::fs::write(
            dir.path().join("plain.app.desktop"),
            "[Desktop Entry]\nName=Plain\nIcon=window-close-symbolic\n",
        )
        .expect("rewrite the entry");
        let mut cfg = default_config();
        cfg.appearance.palette.background = "#040506".into();
        let _ = state.apply_config(cfg);
        draw_with_icons(&mut state, |state| {
            state.ensure_title_raster(id, "title".into(), bar, true);
            state.ensure_button_glyphs(40, 28, [[255; 4]; 3], false);
        });
        // The close button is the same icon, in the text's color there too.
        let (w, h, px) = state.title_rasters[&id].pixels.clone().expect("pixels");
        assert_eq!(raster_px(&px, w, 16, h / 2), state.title_fg(true));
    }

    /// M3 preserve contract: a reload keeps every window row, so it must
    /// also keep those windows' cached title rasters -- purging them would
    /// force a needless re-shape of text that has not changed. (Palette
    /// changes are still invalidated by the raster's own color-keyed cache;
    /// see `a_palette_change_invalidates_a_cached_title_raster`.)
    #[test]
    fn a_config_reload_preserves_cached_rasters_for_surviving_windows() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let id = state.window_manager.add_window(
            "plain.app",
            "survivor",
            1,
            Rectangle {
                x: 0,
                y: 0,
                width: 400,
                height: 300,
            },
        );
        let bar =
            crate::decoration::title_bar_rect(state.window_manager.get(id).expect("w").geometry);
        state.ensure_title_raster(id, "survivor".into(), bar, true);
        assert_eq!(state.title_rasters.len(), 1);

        let _ = state.apply_config(default_config());
        assert!(
            state.window_manager.get(id).is_some(),
            "the window survives the reload"
        );
        assert!(
            state.title_rasters.contains_key(&id),
            "its cached title raster survives too"
        );
    }

    /// The title node is inset by the three buttons, so a long title runs
    /// out of room before it runs underneath the close button.
    #[test]
    fn the_title_raster_is_narrower_than_the_band_by_the_button_span() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let id = state.window_manager.add_window(
            "plain.app",
            "a very long window title that would otherwise run under the buttons",
            1,
            Rectangle {
                x: 0,
                y: 0,
                width: 400,
                height: 300,
            },
        );
        let bar =
            crate::decoration::title_bar_rect(state.window_manager.get(id).expect("w").geometry);
        let title = state.window_manager.get(id).expect("w").title.clone();

        state.ensure_title_raster(id, title, bar, true);
        let (w, h, px) = state
            .title_rasters
            .get(&id)
            .expect("cached")
            .pixels
            .clone()
            .expect("pixels");
        assert_eq!(w, bar.width - 3 * crate::decoration::BUTTON_WIDTH);
        assert_eq!(h, bar.height);
        assert_eq!(px.len(), (w * h * 4) as usize);
    }

    /// The close button's symbol has at least 3:1 on the button, whatever the
    /// palette and whatever state the window and the button are in; and it has
    /// the text's color where that will do.
    // Mutation check: draw it in `title_fg`, or only look at the button at
    // rest, or leave out what the alpha does.
    #[test]
    fn the_close_symbol_shows_on_any_palette() {
        let bar = Rectangle {
            x: 0,
            y: 0,
            width: 400,
            height: 28,
        };
        let default = default_config().appearance.palette;
        let band = default.background.clone();
        let default = (&*default.foreground, &*default.accent);
        let mut palettes = vec![
            default,
            // Light, and with an accent as light.
            ("#4c4f69", "#1e66f5"),
            ("#000000", "#f8f8ff"),
            // The same color twice, mid grey twice, and none that fits.
            ("#89b4fa", "#89b4fa"),
            ("#777777", "#777777"),
            ("#808080", "#767676"),
            ("#ff0000", "#00a000"),
            ("nonsense", ""),
        ];
        let steps = ["00", "33", "66", "99", "cc", "ff"];
        let all: Vec<String> = steps
            .iter()
            .flat_map(|r| steps.iter().map(move |g| (r, g)))
            .flat_map(|(r, g)| steps.iter().map(move |b| format!("#{r}{g}{b}")))
            .collect();
        for accent in &all {
            palettes.extend([("#cdd6f4", &**accent), ("#4c4f69", &**accent)]);
        }
        let bands = [&*band, "#eff1f5", "#ffffff"];
        let palettes = palettes
            .iter()
            .flat_map(|palette| bands.iter().map(move |band| (*band, *palette)));
        for (band, (foreground, accent)) in palettes {
            let (tx, _rx) = crossbeam_channel::unbounded();
            let mut state = State::new(default_config(), tx);
            state.config.appearance.palette.background = band.into();
            state.config.appearance.palette.foreground = foreground.into();
            state.config.appearance.palette.accent = accent.into();
            let band = crate::render::hex_to_rgba(band);
            let id = state.window_manager.add_window("plain.app", "t", 1, bar);
            let rest = state.button_colors()[2];
            let hover =
                crate::wayland::shift_button_color(rest, crate::wayland::ButtonState::Hover);
            let press =
                crate::wayland::shift_button_color(rest, crate::wayland::ButtonState::Pressed);
            for (background, hovered, pressed) in [
                (rest, None, None),
                (hover, Some((id, 2)), None),
                (press, None, Some((id, 2))),
            ] {
                (state.ssd_hover, state.ssd_press) = (hovered, pressed);
                for focused in [true, false] {
                    let [text, _, close] = state.button_fg(id, focused);
                    let on =
                        std::array::from_fn(|i| background[i] + band[i] * (1.0 - background[3]));
                    let ratio = contrast(close, on);
                    assert!(
                        ratio >= 3.0,
                        "{foreground} on {accent} {hovered:?} {pressed:?}: {ratio}"
                    );
                    if contrast(text, on) >= 3.0 {
                        assert_eq!(close, text, "{foreground} on {accent}");
                    }
                }
            }
        }
    }

    /// Button colors are premultiplied (every channel no greater than the
    /// alpha), which is what the wlroots scene graph composites.
    #[test]
    fn button_colors_are_premultiplied() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let state = State::new(default_config(), tx);
        for color in state.button_colors() {
            for channel in &color[..3] {
                assert!(
                    *channel <= color[3] + f32::EPSILON,
                    "{color:?} is not premultiplied"
                );
            }
        }
    }

    // --- Task 14: snap preview rect, model-level unmapped, reload gap-close ---

    /// Without a runtime attached, `sync_snap_preview` is a seam no-op both
    /// ways -- but the `Option` field must still mirror `snap_preview`
    /// exactly (no stale id kept). The runtime-backed version of this test
    /// lives in `tests/headless_boot.rs`.
    #[test]
    fn snap_preview_rect_bookkeeping_follows_the_preview() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.snap_preview = Some(Rectangle {
            x: 0,
            y: 0,
            width: 400,
            height: 600,
        });
        state.sync_snap_preview();
        state.snap_preview = None;
        state.sync_snap_preview();
        assert!(state.snap_preview_rect.is_none());
    }

    /// Task 3 (wlr-port M3): the snap-preview rect is model-only overlay
    /// chrome, never a hit target. `window_at_point` consults only
    /// `window_manager`'s windows, so a click inside both an active preview
    /// and the window it overlaps must still resolve to the window -- this
    /// pins the model contract that `sync_snap_preview` is meant to preserve
    /// at the wlr layer too.
    #[test]
    fn a_click_under_an_active_snap_preview_hits_the_window() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let id = state.window_manager.add_window(
            "app",
            "t",
            1,
            Rectangle {
                x: 100,
                y: 100,
                width: 300,
                height: 200,
            },
        );
        state.snap_preview = Some(Rectangle {
            x: 0,
            y: 0,
            width: 400,
            height: 600,
        });
        state.sync_snap_preview();
        // The window at a point inside both the preview and the window must
        // still resolve to the window -- the preview rect is not a hit
        // target.
        assert_eq!(state.window_at_point((150, 150)), Some(id));
    }

    /// Task 14 Step 2: `ToplevelHandler::unmapped` now moves focus to the
    /// next mapped candidate on the same workspace when it unmaps the
    /// focused window, the same shape `set_minimized_and_reconcile` already
    /// gives minimizing the focused window.
    #[test]
    fn unmapping_the_focused_window_moves_focus_to_the_next_candidate() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let a = state.window_manager.add_window("a", "a", 1, DEFAULT_GEO);
        let b = state.window_manager.add_window("b", "b", 1, DEFAULT_GEO);
        let key_b = crate::wayland::ToplevelKey::for_test(2);
        state.wayland.bind(b, key_b);
        assert_eq!(state.window_manager.focused_window().map(|w| w.id), Some(b));

        wlr::ToplevelHandler::unmapped(&mut state, key_b.0);

        assert_eq!(state.window_manager.get(b).map(|w| w.mapped), Some(false));
        assert_eq!(
            state.window_manager.focused_window().map(|w| w.id),
            Some(a),
            "focus must fall to the next mapped candidate"
        );
    }

    /// Step 2's focus-refusal decision, exercised through the D-Bus surface:
    /// `Focus` on an unmapped window's id must refuse, not remap-safely
    /// no-op.
    #[test]
    fn handle_command_focus_refuses_an_unmapped_window() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let a = state.window_manager.add_window("a", "a", 1, DEFAULT_GEO);
        state.window_manager.set_mapped(a, false).unwrap();
        assert_eq!(
            state.handle_command(crate::dbus::DbCommand::Focus(a)),
            None,
            "an unmapped window must never be focused via D-Bus either"
        );
    }

    /// Baseline DBus surface audit (Step 3): `GetState` had no direct
    /// `handle_command` test anywhere in the workspace -- the round trip is
    /// via `reply_tx`, not the model, so nothing else in this file happened
    /// to cover it.
    #[test]
    fn handle_command_get_state_replies_with_a_snapshot() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.window_manager.add_window("app", "t", 1, DEFAULT_GEO);
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        assert_eq!(
            state.handle_command(crate::dbus::DbCommand::GetState(reply_tx)),
            Some(())
        );
        let snapshot = reply_rx
            .try_recv()
            .expect("GetState must reply synchronously");
        assert_eq!(snapshot.windows.len(), 1);
    }

    /// Baseline DBus surface audit (Step 3): `Quit` likewise had no direct
    /// `handle_command` test -- every existing coverage went through
    /// `apply_action("quit")` or sent the command on a channel a live loop
    /// drains, never `handle_command` itself.
    #[test]
    fn handle_command_quit_sets_the_quitting_flag() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        // Mutation checks: go by every one; answer for every one.
        let quit = crate::dbus::DbCommand::Quit;
        for (time, ends) in [(0, false), (10, true)] {
            let until = icedtea_contract::Expiry::after(std::time::Duration::from_secs(time));
            let (reply, answer) = crossbeam_channel::bounded(1);
            assert_eq!(state.handle_command(quit(until, reply)), Some(()));
            assert_eq!(state.quitting, ends, "nobody expects that any more");
            assert_eq!(answer.recv().is_ok(), ends);
        }
    }

    /// Reload audit (Step 3): a config with a new background color lands
    /// through the reload path and `state.config` reflects it. This baseline
    /// already worked before this task (`apply_config` swaps `self.config`
    /// wholesale) -- documented here rather than left unasserted.
    #[test]
    fn reload_applies_appearance_to_live_state() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let mut cfg = default_config();
        cfg.appearance.palette.background = "#ff0000".into();
        state.apply_reloaded_config(cfg);
        assert_eq!(state.config.appearance.palette.background, "#ff0000");
    }

    /// Reload audit (Step 3): a reloaded config with an unparseable key
    /// takes the same warn-and-skip path load-time validation uses
    /// (`input::warn_about_keybindings`, already called from `apply_config`)
    /// rather than panicking or poisoning the rest of the map.
    #[test]
    fn reload_revalidates_keybindings() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let mut cfg = default_config();
        cfg.keybindings.insert(
            "broken".into(),
            icedtea_registry_schema::KeyCombo {
                modifiers: vec![],
                key: "NoSuchKeysym".into(),
            },
        );
        state.apply_reloaded_config(cfg);
        // Surviving proof: the compositor did not panic and a real binding
        // still resolves to a real keysym.
        let combo = &state.config.keybindings["quit"];
        assert!(crate::input::key_name_to_keysym(&combo.key) != 0);
    }

    /// Reload gap-close (Step 3): an `appearance.wallpaper` path change
    /// clears the decoded image so no stale pixels survive under the new
    /// path -- the fresh decode is spawned but this test doesn't wait on it
    /// (the point under test is that the *old* image is gone immediately,
    /// not that the new one has landed yet).
    #[test]
    fn reload_swaps_the_wallpaper_when_the_path_changed() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state
            .wallpaper
            .set_decoded(Some(image::RgbaImage::from_pixel(
                1,
                1,
                image::Rgba([0, 0, 0, 255]),
            )));
        let mut cfg = default_config();
        cfg.appearance.wallpaper = Some("/nonexistent/new.png".into());
        state.apply_reloaded_config(cfg);
        assert!(
            state.wallpaper.decoded().is_none(),
            "stale wallpaper must not survive a path change"
        );
    }

    /// The wallpaper path staying the same across a reload must not tear
    /// down and respawn the decode worker for no reason.
    #[test]
    fn reload_leaves_the_wallpaper_alone_when_the_path_is_unchanged() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let image = image::RgbaImage::from_pixel(1, 1, image::Rgba([9, 9, 9, 255]));
        state.wallpaper.set_decoded(Some(image.clone()));
        let cfg = default_config(); // same (absent) wallpaper as boot
        state.apply_reloaded_config(cfg);
        assert_eq!(
            state.wallpaper.decoded(),
            Some(&image),
            "an unrelated reload must not clear the wallpaper"
        );
    }

    // --- Task 17: multi-output placement and hotplug migration ---

    #[test]
    fn placement_targets_the_output_under_the_pointer() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        state.create_output(
            1,
            Rectangle {
                x: 800,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        // Without a runtime, pointer_position is unavailable: output_for_pointer
        // must fall back to the lowest index deterministically.
        assert_eq!(state.output_for_pointer(), Some(0));
    }

    #[test]
    fn windows_migrate_off_a_removed_output() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        state.create_output(
            1,
            Rectangle {
                x: 800,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let id = state.window_manager.add_window(
            "app",
            "t",
            1,
            Rectangle {
                x: 900,
                y: 50,
                width: 300,
                height: 200,
            },
        );
        let dead = state.outputs.remove(&1).expect("output 1");
        state.output_is_gone(&dead);
        state.arrange_layers();
        let w = state.window_manager.get(id).expect("window survives");
        let survivor = state.outputs[&0].geometry;
        assert!(
            w.geometry.x >= survivor.x
                && w.geometry.x + w.geometry.width <= survivor.x + survivor.width,
            "window must land inside the surviving output, got {:?}",
            w.geometry
        );
    }

    /// Outputs that move, change their size, are turned, go and come, in any order: each window
    /// stays on its output, at its place there if that is no smaller, and within reach. One that
    /// is maximized, snapped or fullscreen has the output's measures, and what it goes back to
    /// follows as well. The windows of one that is gone go to the first there is, or wait for it.
    // Mutation checks: leave any of the kinds, or what they go back to, where they are; go by
    // where the outputs are now, or by their boxes alone; do not bring in those of a smaller output, or those
    // whose title bar is above all; forget one that is gone while there is none.
    #[test]
    fn windows_follow_their_outputs() {
        #[derive(Clone, Copy, Debug)]
        enum Change {
            // The left one gets smaller, and the right one moves up to it.
            Scale,
            ScaleBack,
            Swap,
            Below,
            Turn,
            // One after the other, as with a mode.
            Grow,
            Unplug(usize),
            Plug(usize),
        }
        const CHANGES: [Change; 10] = [
            Change::Scale,
            Change::ScaleBack,
            Change::Swap,
            Change::Below,
            Change::Turn,
            Change::Grow,
            Change::Unplug(0),
            Change::Unplug(1),
            Change::Plug(0),
            Change::Plug(1),
        ];
        let rect = |x, y, width, height| Rectangle {
            x,
            y,
            width,
            height,
        };
        let start = [rect(0, 0, 1280, 800), rect(1280, 0, 1280, 800)];
        // Where it floats, and what else it is.
        let kinds = [
            ("floats on the left", rect(100, 100, 400, 300), 0),
            ("floats on the right", rect(1800, 206, 400, 300), 1),
            ("floats across, on the left", rect(1000, 300, 500, 300), 0),
            ("floats across, on the right", rect(1150, 300, 500, 300), 1),
            ("floats above", rect(1500, -20, 400, 300), 1),
            ("large", rect(1290, 5, 1260, 790), 1),
            ("snapped", rect(1700, 100, 400, 300), 1),
            ("maximized", rect(1750, 150, 400, 300), 1),
            ("fullscreen", rect(1600, 200, 400, 300), 1),
            ("fullscreen over maximized", rect(1650, 250, 400, 300), 1),
            ("fullscreen over snapped", rect(1650, 250, 400, 300), 1),
        ];
        for run in 0..CHANGES.len().pow(3) {
            let count = CHANGES.len();
            let changes = [0, 1, 2].map(|i| CHANGES[run / count.pow(i) % count]);
            let (tx, _rx) = crossbeam_channel::unbounded();
            let mut state = State::new(default_config(), tx);
            let gap = state.config.appearance.snap_gap;
            state.create_output(0, start[0]);
            state.create_output(1, start[1]);
            state.arrange_layers();
            // The number of each output while it is there, and its box.
            let mut outputs = [(Some(0), start[0]), (Some(1), start[1])];
            let mut next = 2;
            let mut windows = Vec::new();
            for (name, floating, on) in kinds {
                let id = state.window_manager.add_window("app", name, 1, floating);
                let snaps = name.contains("snapped");
                if snaps {
                    state.snap(id, SnapZone::Left).unwrap();
                    // The pointer is on none, so it was snapped on the first.
                    let there = layout::snapped_geometry(start[1], SnapZone::Left, gap);
                    state.window_manager.set_geometry(id, there).unwrap();
                }
                if name.contains("maximized") {
                    state.set_maximized_target(id, true).unwrap();
                }
                if name.contains("fullscreen") {
                    state.set_fullscreen_target(id, true).unwrap();
                }
                windows.push((name, id, floating, on));
            }
            let in_reach = |outputs: &[(Option<u32>, Rectangle)], w: Rectangle| {
                outputs.iter().filter(|(on, _)| on.is_some()).any(|(_, o)| {
                    let shows = (w.x + w.width).min(o.x + o.width) - w.x.max(o.x);
                    shows >= 50 && w.y >= o.y && w.y + 28 <= o.y + o.height
                })
            };

            for (step, change) in changes.into_iter().enumerate() {
                let case = format!("{:?}", &changes[..=step]);
                let was = outputs;
                match change {
                    Change::Scale => {
                        outputs[0].1 = rect(0, 0, 853, 533);
                        outputs[1].1 = rect(853, 0, 1280, 800);
                    }
                    Change::ScaleBack => {
                        outputs[0].1 = start[0];
                        outputs[1].1 = start[1];
                    }
                    Change::Swap => {
                        outputs[1].1.x = 0;
                        outputs[1].1.y = 0;
                        outputs[0].1.x = outputs[1].1.width;
                        outputs[0].1.y = 0;
                    }
                    Change::Below => {
                        outputs[1].1.x = 0;
                        outputs[1].1.y = outputs[0].1.y + outputs[0].1.height;
                    }
                    Change::Turn => {
                        let turned = outputs[1].1;
                        outputs[1].1 = rect(turned.x, turned.y, turned.height, turned.width);
                    }
                    Change::Grow => {
                        outputs[0].1 = rect(0, 0, 1920, 1080);
                        let left = outputs[0].0.and_then(|on| state.outputs.get_mut(&on));
                        if let Some(left) = left {
                            left.geometry = outputs[0].1;
                            state.arrange_layers();
                        }
                        outputs[1].1.x = 1920;
                        outputs[1].1.y = 0;
                    }
                    Change::Unplug(i) => {
                        let gone = outputs[i].0.take();
                        if let Some(gone) = gone.and_then(|on| state.outputs.remove(&on)) {
                            state.output_is_gone(&gone);
                        }
                    }
                    Change::Plug(i) => {
                        if outputs[i].0.is_none() {
                            outputs[i].0 = Some(next);
                            state.create_output(next, outputs[i].1);
                            next += 1;
                        }
                    }
                }
                for (on, geometry) in outputs {
                    if let Some(output) = on.and_then(|on| state.outputs.get_mut(&on)) {
                        output.geometry = geometry;
                    }
                }
                state.arrange_layers();
                if outputs == was {
                    continue;
                }

                let first = outputs.iter().enumerate();
                let first = first.filter_map(|(i, (on, _))| Some((on.as_ref()?, i)));
                let Some((_, first)) = first.min() else {
                    continue;
                };
                for (name, id, floating, on) in &mut windows {
                    let case = format!("{case}, {name}");
                    let from = was[*on].1;
                    if outputs[*on].0.is_none() {
                        *on = first;
                    }
                    let to = outputs[*on].1;
                    let below = state.placement(*id).unwrap();
                    let back = state.floating.get(id).map_or(below, |f| f.geometry);
                    assert!(in_reach(&outputs, back), "{case}: {back:?}");
                    let shrinks = to.width < from.width || to.height < from.height;
                    let moved = rect(
                        floating.x + to.x - from.x,
                        floating.y + to.y - from.y,
                        floating.width,
                        floating.height,
                    );
                    if !shrinks && in_reach(&outputs, moved) {
                        assert_eq!(back, moved, "{case}");
                    } else {
                        // All of it, if there is room.
                        assert!(back.x >= to.x && back.y >= to.y, "{case}: {back:?}");
                        let spare = |place: i32, size: i32, from: i32, all: i32| {
                            place == from || place + size <= from + all
                        };
                        assert!(spare(back.x, back.width, to.x, to.width), "{case}");
                        assert!(spare(back.y, back.height, to.y, to.height), "{case}");
                        assert_eq!((back.width, back.height), (moved.width, moved.height));
                    }
                    *floating = back;
                    if name.contains("snapped") {
                        let there = layout::snapped_geometry(to, SnapZone::Left, gap);
                        assert_eq!(below, there, "{case}");
                    } else if name.contains("maximized") {
                        assert_eq!(below, layout::maximized_geometry(to, gap), "{case}");
                    }
                    let shown = state.window_manager.get(*id).unwrap().geometry;
                    let is_fullscreen = name.contains("fullscreen");
                    let expected = if is_fullscreen { to } else { below };
                    assert_eq!(shown, expected, "{case}");
                }
            }
        }
    }

    /// A change of one output ends a resize, as if it had not begun, and leaves a window on
    /// another one be: also one that its client draws smaller than the zone it is snapped to.
    // Mutation checks: go on with the resize; lay out all that is snapped.
    #[test]
    fn an_output_that_moves_takes_only_its_own_windows_along() {
        let (mut state, _rx) = state_with_output(1000, 800);
        let place = |x| Rectangle {
            x,
            y: 0,
            width: 1000,
            height: 800,
        };
        state.create_output(1, place(1000));
        state.arrange_layers();
        let snapped = state.window_manager.add_window("a", "A", 1, DEFAULT_GEO);
        state.snap(snapped, SnapZone::Left).unwrap();
        let drawn = wlr::Box2D {
            x: 0,
            y: 0,
            width: 400,
            height: 500,
        };
        state.adopt_drawn_size(snapped, drawn);
        let before = state.window_manager.get(snapped).unwrap().geometry;
        assert_eq!(before.width, 400);
        let key = crate::wayland::ToplevelKey::for_test(1);
        state.new_toplevel(key, "b", "B", 1);
        let resized = state.wayland.window_for(key).unwrap();
        let geometry = Rectangle {
            x: 1200,
            y: 100,
            width: 300,
            height: 200,
        };
        state.window_manager.set_geometry(resized, geometry);
        let edges = input::ResizeEdges {
            right: true,
            ..Default::default()
        };
        state.resize.begin(resized, edges, geometry, (1500, 200));
        state.held = state.held_as_it_is(resized);
        let pointer = (1600, 200);
        state.handle_pointer(PointerEvent::Motion { pointer });

        state.outputs.get_mut(&1).unwrap().geometry = place(1500);
        state.arrange_layers();
        let geometry = |id| state.window_manager.get(id).unwrap().geometry;
        assert_eq!(geometry(snapped), before);
        let expected = Rectangle {
            x: 1700,
            y: 100,
            width: 300,
            height: 200,
        };
        assert_eq!(geometry(resized), expected);
        assert_eq!(state.resize.window_id(), None);
    }

    /// The output of a window whose center is on none.
    // Mutation checks: take the first one; do not look at how much is on it, or how near it is;
    // take one that has only just come.
    #[test]
    fn a_window_beside_the_outputs_belongs_to_the_one_that_shows_most_of_it() {
        let rect = |x, y, width, height| Rectangle {
            x,
            y,
            width,
            height,
        };
        for (frame, on) in [
            (rect(1700, 100, 400, 300), 1),
            // 100 pixels of it are on the left one, and 200 on the right.
            (rect(900, 750, 300, 200), 1),
            (rect(800, 750, 300, 200), 0),
            (rect(2300, 100, 100, 100), 1),
            (rect(-900, 100, 100, 100), 0),
            (rect(1500, 900, 100, 100), 1),
        ] {
            let (mut state, _rx) = state_with_output(1000, 800);
            state.create_output(1, rect(1000, 0, 1000, 800));
            state.arrange_layers();
            assert_eq!(state.followed(frame, None).unwrap().0, on, "{frame:?}");
            // The left one gets smaller, and the right one moves up to it.
            let id = state.window_manager.add_window("a", "A", 1, frame);
            state.outputs.get_mut(&0).unwrap().geometry.width = 600;
            state.outputs.get_mut(&1).unwrap().geometry.x = 600;
            // It is in the place that another one had, and says nothing of any window.
            state.create_output(2, rect(1600, 0, 1000, 1000));
            state.arrange_layers();
            let is = state.window_manager.get(id).unwrap().geometry;
            if on == 1 {
                assert_eq!(is.x, frame.x - 400, "{frame:?}");
            } else {
                assert!(is.x >= 0 && is.x + is.width <= 600, "{frame:?}: {is:?}");
            }
        }
    }

    /// Another gap counts at once, and not when a panel says something next, which then ends no
    /// drag.
    // Mutation check: do not arrange with the gap.
    #[test]
    fn a_new_gap_is_there_at_once() {
        let (mut state, _rx) = state_with_output(1000, 800);
        state.arrange_layers();
        let maximized = state.window_manager.add_window("a", "A", 1, DEFAULT_GEO);
        state.set_maximized_target(maximized, true).unwrap();
        let snapped = state.window_manager.add_window("b", "B", 1, DEFAULT_GEO);
        state.snap(snapped, SnapZone::Left).unwrap();
        let mut config = state.config.clone();
        config.appearance.snap_gap += 20;
        let gap = config.appearance.snap_gap;
        state.apply_reloaded_config(config.clone());
        let output = state.outputs[&0].usable;
        let is = |state: &State, id| state.window_manager.get(id).unwrap().geometry;
        let expected = layout::maximized_geometry(output, gap);
        assert_eq!(is(&state, maximized), expected);
        let expected = layout::snapped_geometry(output, SnapZone::Left, gap);
        assert_eq!(is(&state, snapped), expected);
    }

    /// Whatever the pointer is doing to a window, another gap leaves it where it would be had the
    /// pointer let go before: a drag is taken back, and a resize keeps its size. Any other setting
    /// leaves the pointer to it.
    // Mutation checks: take a resize back; have one that is snapped laid out all the same, or
    // stay as it is without having been resized; keep the drag.
    #[test]
    fn a_reload_loses_nothing_of_what_the_pointer_does() {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Kind {
            Floating,
            Snapped,
            Maximized,
        }
        use Kind::{Floating, Maximized, Snapped};
        let by = 40;
        for (kind, resizes, by) in [
            (Floating, false, by),
            (Snapped, false, by),
            (Maximized, false, by),
            (Floating, true, by),
            (Snapped, true, by),
            (Snapped, true, 0),
        ] {
            for has_other_gap in [true, false] {
                let case = format!("{kind:?}, {resizes}, {by}, {has_other_gap}");
                let (mut state, _rx) = state_with_output(1000, 800);
                state.arrange_layers();
                let id = state.window_manager.add_window("a", "A", 1, DEFAULT_GEO);
                match kind {
                    Floating => {}
                    Snapped => state.snap(id, SnapZone::Left).unwrap(),
                    Maximized => state.set_maximized_target(id, true).unwrap(),
                }
                let is = |state: &State| state.window_manager.get(id).unwrap().geometry;
                let before = is(&state);
                let from = (before.x + 60, before.y + 10);
                if resizes {
                    let edges = input::ResizeEdges {
                        right: true,
                        ..Default::default()
                    };
                    state.resize.begin(id, edges, before, from);
                    state.held = state.held_as_it_is(id);
                } else {
                    state.begin_drag(id, before, from);
                }
                let pointer = (from.0 + by, from.1);
                state.handle_pointer(PointerEvent::Motion { pointer });

                let mut config = state.config.clone();
                if has_other_gap {
                    config.appearance.snap_gap += 20;
                } else {
                    config.appearance.palette.accent = "#ffffff".into();
                }
                let gap = config.appearance.snap_gap;
                state.apply_reloaded_config(config);
                let grabbed = state.drag.window_id().or(state.resize.window_id());
                assert_eq!(grabbed.is_none(), has_other_gap, "{case}");
                if !has_other_gap {
                    continue;
                }
                let output = state.outputs[&0].usable;
                let resized = Rectangle {
                    width: before.width + by,
                    ..before
                };
                let expected = match kind {
                    _ if resizes && by != 0 => resized,
                    Floating => before,
                    Snapped => layout::snapped_geometry(output, SnapZone::Left, gap),
                    Maximized => layout::maximized_geometry(output, gap),
                };
                assert_eq!(is(&state), expected, "{case}");
                state.handle_pointer(PointerEvent::Release { pointer });
                assert_eq!(is(&state), expected, "{case}: let go");
                state.snap_restore(id);
                let expected = if resizes && by != 0 {
                    resized
                } else {
                    DEFAULT_GEO
                };
                let is = is(&state);
                assert_eq!(
                    (is.width, is.height),
                    (expected.width, expected.height),
                    "{case}: floats"
                );
            }
        }
    }

    /// Where a window belongs does not depend on who asks: on none, it is the output that shows
    /// most of it, or the nearest, and not the first or that of the pointer.
    // Mutation check: take the first one for a window whose center is on none.
    #[test]
    fn a_window_beside_the_outputs_is_maximized_on_its_own() {
        let rect = |x, y, width, height| Rectangle {
            x,
            y,
            width,
            height,
        };
        for frame in [rect(900, 750, 300, 200), rect(2300, 100, 100, 100)] {
            let (mut state, _rx) = state_with_output(1000, 800);
            state.create_output(1, rect(1000, 0, 1000, 800));
            state.arrange_layers();
            let id = state.window_manager.add_window("a", "A", 1, frame);
            let is = |state: &State| state.window_manager.get(id).unwrap().geometry;
            state.set_maximized_target(id, true).unwrap();
            assert!(is(&state).x >= 1000, "{frame:?}: {:?}", is(&state));
            state.set_maximized_target(id, false).unwrap();
            state.set_fullscreen_target(id, true).unwrap();
            assert_eq!(is(&state), rect(1000, 0, 1000, 800), "{frame:?}");
        }
    }

    #[test]
    fn migration_with_no_surviving_output_keeps_geometry() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let id = state.window_manager.add_window(
            "app",
            "t",
            1,
            Rectangle {
                x: 10,
                y: 10,
                width: 300,
                height: 200,
            },
        );
        let dead = state.outputs.remove(&0).expect("output 0");
        state.output_is_gone(&dead);
        state.arrange_layers(); // zero outputs left: must not panic, must not move
        assert_eq!(state.window_manager.get(id).expect("w").geometry.x, 10);
    }

    /// Review fix: `new_toplevel`'s cascade placement used to read
    /// `outputs.values().next()` -- arbitrary `HashMap` iteration order, not
    /// even deterministic -- instead of routing through `output_for_pointer`
    /// like the other three placement consumers. With no runtime attached
    /// (the fallback path), `output_for_pointer` always resolves to the
    /// lowest index, so a two-output state must place a new window inside
    /// output 0's box every time, and the cascade origin itself must come
    /// from that box's own `(x, y)` -- not `(0, 0)` -- so this also pins
    /// down that the placeholder-1920x1080 fallback rect isn't what's
    /// actually feeding `cascade_point_in` here.
    #[test]
    fn new_toplevel_cascades_inside_the_lowest_index_output_without_a_runtime() {
        use crate::wayland::ToplevelKey;

        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 1000,
                y: 2000,
                width: 800,
                height: 600,
            },
        );
        state.create_output(
            1,
            Rectangle {
                x: 1800,
                y: 2000,
                width: 800,
                height: 600,
            },
        );

        let key = ToplevelKey::for_test(1);
        state.new_toplevel(key, "app", "t", 1);
        let id = state.wayland.window_for(key).expect("bound");
        let geo = state.window_manager.get(id).expect("model row").geometry;

        let output0 = state.outputs[&0].geometry;
        assert!(
            geo.x >= output0.x
                && geo.x + geo.width <= output0.x + output0.width
                && geo.y >= output0.y
                && geo.y + geo.height <= output0.y + output0.height,
            "the new window must cascade inside output 0's box, got {geo:?}, output 0 is {output0:?}"
        );
        // The cascade origin for the very first window in a workspace is the
        // output box's own top-left corner (`cascade_point_in` with no
        // occupied rects yet) -- pinning that it's `output0`'s `(x, y)`
        // (1000, 2000), not `(0, 0)`, is what actually distinguishes "used
        // the real box" from "used the (0,0)-origin fallback rect."
        assert_eq!(
            (geo.x, geo.y),
            (output0.x, output0.y),
            "cascade origin must be the output box's own (x, y)"
        );
    }

    // --- Task 20: layer-shell arrangement and exclusive zones ---

    #[test]
    fn an_exclusive_top_panel_shrinks_the_usable_area() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        state.layers.insert(
            wlr::LayerSurfaceId::dangling_for_test(),
            LayerEntry {
                output: 0,
                sequence: 0,
                layer: wlr::Layer::Top,
                anchor: wlr::Anchor {
                    top: true,
                    left: true,
                    right: true,
                    bottom: false,
                },
                exclusive: 30,
                size: (800, 30),
                interactive: false,
                mapped: true,
                last_configured: None,
                margin: (0, 0, 0, 0),
            },
        );
        state.arrange_layers();
        let usable = state.outputs[&0].usable;
        assert_eq!(
            usable,
            Rectangle {
                x: 0,
                y: 30,
                width: 800,
                height: 570
            }
        );
    }

    /// C1/I5's maximize helper (`maximize_applies_output_geometry_and_restores_it`)
    /// proves maximize tracks `geometry` when there is no panel; this proves
    /// it tracks `usable` once one exists, and that fullscreen -- which
    /// covers panels by definition -- keeps ignoring it.
    #[test]
    fn maximize_respects_the_usable_area_but_fullscreen_ignores_it() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        // Snapping/maximize geometry math (`layout::maximized_geometry`)
        // also insets by `appearance.snap_gap`; zero it here so the
        // expected numbers below are the panel's carve alone, not a mix of
        // the carve and an unrelated gap constant.
        state.config.appearance.snap_gap = 0;
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        state.layers.insert(
            wlr::LayerSurfaceId::dangling_for_test(),
            LayerEntry {
                output: 0,
                sequence: 0,
                layer: wlr::Layer::Top,
                anchor: wlr::Anchor {
                    top: true,
                    left: true,
                    right: true,
                    bottom: false,
                },
                exclusive: 30,
                size: (800, 30),
                interactive: false,
                mapped: true,
                last_configured: None,
                margin: (0, 0, 0, 0),
            },
        );
        state.arrange_layers();
        assert_eq!(
            state.outputs[&0].usable,
            Rectangle {
                x: 0,
                y: 30,
                width: 800,
                height: 570
            }
        );

        let id = state.window_manager.add_window(
            "app",
            "t",
            1,
            Rectangle {
                x: 40,
                y: 50,
                width: 300,
                height: 200,
            },
        );

        // Maximize via the D-Bus command path (the established pattern):
        // its geometry must equal `usable`, the panel's zone excluded.
        state
            .handle_command(crate::dbus::DbCommand::Maximize(id, true))
            .unwrap();
        assert_eq!(
            state.window_manager.get(id).unwrap().geometry,
            state.outputs[&0].usable,
            "maximize must exclude the panel's exclusive zone"
        );

        // Unmaximize, then fullscreen: fullscreen covers panels by
        // definition, so its geometry must equal the *full* output
        // geometry, not `usable`.
        state
            .handle_command(crate::dbus::DbCommand::Maximize(id, false))
            .unwrap();
        state
            .handle_command(crate::dbus::DbCommand::Fullscreen(id, true))
            .unwrap();
        assert_eq!(
            state.window_manager.get(id).unwrap().geometry,
            state.outputs[&0].geometry,
            "fullscreen must ignore the panel's exclusive zone"
        );
    }

    // --- Task 20 review: J1, J2, J3, M4, M5 ---

    fn top_panel_entry(exclusive: i32, mapped: bool) -> LayerEntry {
        LayerEntry {
            output: 0,
            sequence: 0,
            layer: wlr::Layer::Top,
            anchor: wlr::Anchor {
                top: true,
                left: true,
                right: true,
                bottom: false,
            },
            exclusive,
            size: (800, exclusive as u32),
            interactive: false,
            mapped,
            last_configured: None,
            margin: (0, 0, 0, 0),
        }
    }

    /// What is placed next to the caret goes by the surface that has the
    /// keyboard, not by the focused window behind it.
    #[test]
    fn the_keyboard_surface_is_the_layer_that_has_it_over_the_focused_window() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        let output = |x| Rectangle {
            x,
            y: 0,
            width: 800,
            height: 600,
        };
        state.create_output(0, output(0));
        state.create_output(1, output(800));
        assert_eq!(state.keyboard_surface(), (None, None));

        let frame = Rectangle {
            x: 100,
            y: 50,
            width: 300,
            height: 200,
        };
        let window = state.window_manager.add_window("app", "t", 1, frame);
        state.window_manager.focus(window);
        let (origin, on) = state.keyboard_surface();
        assert_eq!(origin, state.root_surface_origin(PopupRoot::Window(window)));
        assert_eq!(on, Some(0));

        let id = wlr::LayerSurfaceId::dangling_for_test();
        let mut entry = top_panel_entry(30, true);
        entry.output = 1;
        state.layers.insert(id, entry);
        assert_eq!(state.keyboard_surface(), (origin, Some(0)));
        state.layer_focus = Some(id);
        assert_eq!(state.keyboard_surface(), (Some((800, 0)), Some(1)));
    }

    /// J2: an unmapped entry must not reserve; mapping starts reserving;
    /// unmapping gives the space back. Previously `arrange_layers`' fold had
    /// no mapped check at all, so an unmapped-but-not-yet-destroyed panel
    /// left a permanent hole in the workspace.
    #[test]
    fn an_unmapped_layer_entry_does_not_reserve_until_mapped() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let id = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(id, top_panel_entry(30, false));

        state.arrange_layers();
        assert_eq!(
            state.outputs[&0].usable,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600
            },
            "an unmapped entry must not reserve"
        );

        state.layers.get_mut(&id).unwrap().mapped = true;
        state.arrange_layers();
        assert_eq!(
            state.outputs[&0].usable,
            Rectangle {
                x: 0,
                y: 30,
                width: 800,
                height: 570
            },
            "mapping must start reserving"
        );

        state.layers.get_mut(&id).unwrap().mapped = false;
        state.arrange_layers();
        assert_eq!(
            state.outputs[&0].usable,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600
            },
            "unmapping must give the space back"
        );
    }

    /// M4: a second `arrange_layers` pass with nothing changed must not
    /// re-emit for a maximized window -- `WindowManager::set_geometry`
    /// emits `WindowUpdated` unconditionally, so without the "does the
    /// target actually differ" guard, a panel redrawing at its own frame
    /// rate produced one signal (and one client configure) per maximized
    /// window, per panel frame, with byte-identical geometry.
    #[test]
    fn arrange_layers_does_not_resync_a_maximized_window_when_the_target_is_unchanged() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.config.appearance.snap_gap = 0;
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let panel_id = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(panel_id, top_panel_entry(30, true));

        let id = state.window_manager.add_window(
            "app",
            "t",
            1,
            Rectangle {
                x: 0,
                y: 0,
                width: 300,
                height: 200,
            },
        );
        // Maximized before the panel's zone is folded into `usable` (that
        // only happens inside `arrange_layers`), so the first arrange
        // below genuinely changes the target and must emit.
        state
            .handle_command(crate::dbus::DbCommand::Maximize(id, true))
            .unwrap();
        while rx.try_recv().is_ok() {}

        state.arrange_layers();
        assert!(
            rx.try_recv().is_ok(),
            "the first arrange changes the target and must emit"
        );
        while rx.try_recv().is_ok() {}

        state.arrange_layers();
        assert!(
            rx.try_recv().is_err(),
            "an unchanged maximize target must not re-emit"
        );
    }

    /// J1: `arrange_layers` re-homes each maximized window through its own
    /// frame center, not a single pointer-derived output -- otherwise an
    /// unrelated panel commit on output 1 could teleport a maximized window
    /// that is actually on output 1 onto output 0's `usable` rect merely
    /// because the pointer (with no attached runtime, `output_for_pointer`'s
    /// own fallback: the lowest index) resolved to output 0.
    #[test]
    fn arrange_layers_resyncs_a_maximized_window_against_its_own_output_not_the_pointers() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.config.appearance.snap_gap = 0;
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        state.create_output(
            1,
            Rectangle {
                x: 800,
                y: 0,
                width: 800,
                height: 600,
            },
        );

        // Maximized on output 1.
        let id = state.window_manager.add_window(
            "app",
            "t",
            1,
            Rectangle {
                x: 810,
                y: 10,
                width: 300,
                height: 200,
            },
        );
        state
            .window_manager
            .set_geometry(
                id,
                Rectangle {
                    x: 800,
                    y: 0,
                    width: 800,
                    height: 600,
                },
            )
            .unwrap();
        state.window_manager.set_maximized(id, true).unwrap();

        // A panel maps on output 1 -- with no runtime attached,
        // `output_for_pointer`'s fallback is the *lowest* index, output 0,
        // which is exactly the wrong output for this window.
        let panel_id = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(
            panel_id,
            LayerEntry {
                output: 1,
                sequence: 0,
                layer: wlr::Layer::Top,
                anchor: wlr::Anchor {
                    top: true,
                    left: true,
                    right: true,
                    bottom: false,
                },
                exclusive: 30,
                size: (800, 30),
                interactive: false,
                mapped: true,
                last_configured: None,
                margin: (0, 0, 0, 0),
            },
        );
        state.arrange_layers();

        let geo = state.window_manager.get(id).unwrap().geometry;
        assert_eq!(
            geo, state.outputs[&1].usable,
            "must track output 1's usable rect, not output 0's"
        );
        assert!(
            geo.x >= 800,
            "must not have teleported onto output 0, got {geo:?}"
        );
    }

    /// M5: a layer surface with no output at all when the sweep runs is a
    /// no-op, correctly (left parked for the next call, not dropped); once
    /// an output exists, the sweep re-homes it.
    #[test]
    fn resolve_orphaned_layers_configures_a_layer_surface_parked_with_no_output() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        let id = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(
            id,
            LayerEntry {
                output: NO_OUTPUT,
                ..top_panel_entry(30, false)
            },
        );

        state.resolve_orphaned_layers();
        assert_eq!(
            state.layers[&id].output, NO_OUTPUT,
            "no output exists yet: must stay parked, not vanish"
        );

        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        state.resolve_orphaned_layers();
        assert_eq!(
            state.layers[&id].output, 0,
            "must be re-homed the moment an output exists"
        );
    }

    /// M5a: an entry orphaned by its output being removed is re-homed onto
    /// a surviving output -- the layer analogue of `settle_windows`.
    #[test]
    fn resolve_orphaned_layers_rehomes_onto_a_surviving_output() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        state.create_output(
            1,
            Rectangle {
                x: 800,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let id = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(
            id,
            LayerEntry {
                output: 1,
                ..top_panel_entry(30, true)
            },
        );

        // The caller (`OutputHandler::destroyed`) removes the dead output
        // from `self.outputs` before this runs.
        state.outputs.remove(&1);
        state.resolve_orphaned_layers();
        assert_eq!(
            state.layers[&id].output, 0,
            "must re-home onto the surviving output"
        );
    }

    /// The bar goes back to its screen once that is there again, and only then: not to one that
    /// it was on meanwhile.
    // Mutation checks: do not go back; have the last screen be the one to go back to.
    #[test]
    fn a_layer_surface_returns_to_the_output_that_it_had_to_leave() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        let add = |state: &mut State, index: u32, name: &str| {
            let geometry = Rectangle {
                x: 800 * i32::try_from(index).expect("small"),
                y: 0,
                width: 800,
                height: 600,
            };
            state.create_output(index, geometry);
            state.outputs.get_mut(&index).expect("added").name = name.to_string();
            state.resolve_orphaned_layers();
        };
        let remove = |state: &mut State, index: u32| {
            let dead = state.outputs.remove(&index).expect("it is there");
            state.output_is_gone(&dead);
            state.resolve_orphaned_layers();
        };
        add(&mut state, 0, "A");
        add(&mut state, 1, "B");
        let id = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(id, top_panel_entry(30, true));
        assert_eq!(state.layers[&id].output, 0);
        remove(&mut state, 0);
        assert_eq!(state.layers[&id].output, 1);
        add(&mut state, 2, "C");
        assert_eq!(state.layers[&id].output, 1, "that is not its own");
        remove(&mut state, 1);
        assert_eq!(state.layers[&id].output, 2);
        add(&mut state, 3, "B");
        assert_eq!(state.layers[&id].output, 2, "it was there meanwhile only");
        add(&mut state, 4, "A");
        assert_eq!(state.layers[&id].output, 4, "it is back");
        assert!(state.layer_homes.is_empty());
    }

    /// Task 8, M5: each orphaned entry re-homes to whichever surviving
    /// output its own last-known placement's frame center actually sits
    /// over, not a single survivor picked once for the whole batch (the
    /// old `output_for_pointer` heuristic this replaces) -- a panel
    /// already configured onto the far side of a two-output layout must
    /// land on the output whose box it geometrically overlaps, even when
    /// the lowest surviving index is the *other* one.
    #[test]
    fn resolve_orphaned_layers_rehomes_each_entry_by_its_own_frame_center() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        state.create_output(
            1,
            Rectangle {
                x: 800,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        // Orphaned by a third, now-dead output; its own last-configured
        // placement sits squarely inside output 1's box, not output 0's
        // (the lowest index, and what a uniform pointer-derived pick would
        // have chosen instead).
        let id = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(
            id,
            LayerEntry {
                output: 2,
                last_configured: Some((200, 30, 850, 0)),
                ..top_panel_entry(30, true)
            },
        );

        state.resolve_orphaned_layers();
        assert_eq!(
            state.layers[&id].output, 1,
            "must land on the output its own frame center overlaps"
        );
    }

    /// M5: with no surviving output at all, the sweep is a deliberate
    /// no-op -- there is nowhere to re-home to, and the entry is left
    /// exactly where it was for the next call (the next `new_output`) to
    /// try again, rather than panicking or being dropped.
    #[test]
    fn resolve_orphaned_layers_is_a_no_op_with_no_surviving_output() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let id = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(id, top_panel_entry(30, true));

        state.outputs.remove(&0);
        state.resolve_orphaned_layers();
        assert_eq!(
            state.layers[&id].output, 0,
            "left exactly where it was; no survivor to re-home onto"
        );
    }

    /// J3's guard, exercised directly: `true` only while `layer_focus`
    /// names an entry that is still mapped. `None`, a dangling id, and an
    /// unmapped entry must all fall through to the model's own focus.
    #[test]
    fn layer_holds_keyboard_focus_only_while_the_entry_is_mapped() {
        let mut layers: HashMap<wlr::LayerSurfaceId, LayerEntry> = HashMap::new();
        let id = wlr::LayerSurfaceId::dangling_for_test();
        assert!(
            !layer_holds_keyboard_focus(None, &layers),
            "no layer focus at all"
        );
        assert!(
            !layer_holds_keyboard_focus(Some(id), &layers),
            "layer_focus names an entry that does not exist"
        );

        layers.insert(id, top_panel_entry(30, false));
        assert!(
            !layer_holds_keyboard_focus(Some(id), &layers),
            "the entry exists but is unmapped"
        );

        layers.get_mut(&id).unwrap().mapped = true;
        assert!(
            layer_holds_keyboard_focus(Some(id), &layers),
            "a mapped entry must block the model's own focus"
        );
    }

    /// Finding 6: `resize_edges_from_wlr`'s field-by-field mapping, for
    /// every single edge and every corner (two edges at once) --
    /// `begin_client_resize`'s own success path has no headless way to
    /// exercise (see that method's doc), so this is the pure part of it
    /// that stays directly testable.
    #[test]
    fn resize_edges_from_wlr_maps_every_edge_and_corner() {
        let none = wlr::Edges::default();
        assert_eq!(
            resize_edges_from_wlr(none),
            input::ResizeEdges {
                top: false,
                bottom: false,
                left: false,
                right: false
            }
        );

        let top = wlr::Edges { top: true, ..none };
        assert_eq!(
            resize_edges_from_wlr(top),
            input::ResizeEdges {
                top: true,
                bottom: false,
                left: false,
                right: false
            }
        );

        let bottom = wlr::Edges {
            bottom: true,
            ..none
        };
        assert_eq!(
            resize_edges_from_wlr(bottom),
            input::ResizeEdges {
                top: false,
                bottom: true,
                left: false,
                right: false
            }
        );

        let left = wlr::Edges { left: true, ..none };
        assert_eq!(
            resize_edges_from_wlr(left),
            input::ResizeEdges {
                top: false,
                bottom: false,
                left: true,
                right: false
            }
        );

        let right = wlr::Edges {
            right: true,
            ..none
        };
        assert_eq!(
            resize_edges_from_wlr(right),
            input::ResizeEdges {
                top: false,
                bottom: false,
                left: false,
                right: true
            }
        );

        let top_left = wlr::Edges {
            top: true,
            left: true,
            ..none
        };
        assert_eq!(
            resize_edges_from_wlr(top_left),
            input::ResizeEdges {
                top: true,
                bottom: false,
                left: true,
                right: false
            }
        );

        let top_right = wlr::Edges {
            top: true,
            right: true,
            ..none
        };
        assert_eq!(
            resize_edges_from_wlr(top_right),
            input::ResizeEdges {
                top: true,
                bottom: false,
                left: false,
                right: true
            }
        );

        let bottom_left = wlr::Edges {
            bottom: true,
            left: true,
            ..none
        };
        assert_eq!(
            resize_edges_from_wlr(bottom_left),
            input::ResizeEdges {
                top: false,
                bottom: true,
                left: true,
                right: false
            }
        );

        let bottom_right = wlr::Edges {
            bottom: true,
            right: true,
            ..none
        };
        assert_eq!(
            resize_edges_from_wlr(bottom_right),
            input::ResizeEdges {
                top: false,
                bottom: true,
                left: false,
                right: true
            }
        );
    }

    /// J3's wiring: with an interactive panel holding `layer_focus` and a
    /// maximized window present (so `arrange_layers` has something to
    /// re-sync -- the exact path that used to reassert toplevel focus over
    /// the panel's), `arrange_layers` must leave `layer_focus` alone;
    /// unmapping the panel is the one path that legitimately clears it.
    ///
    /// This cannot observe the seat's *real* keyboard target end-to-end --
    /// there is no attached `wlr::Runtime` in a unit test, and the wlr crate
    /// exposes no way to create a virtual keyboard device for a headless
    /// test harness to bind `wl_seat.get_keyboard` against (confirmed: the
    /// harness's headless backend advertises no keyboard capability at all,
    /// so a real client's `get_keyboard` is a protocol error). This is
    /// `layer_focus`'s bookkeeping wired through the real handler methods,
    /// paired with `layer_holds_keyboard_focus`'s own direct proof of the
    /// guard's logic above.
    #[test]
    fn arrange_layers_leaves_layer_focus_alone_and_unmap_clears_it() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let win_id = state.window_manager.add_window(
            "app",
            "t",
            1,
            Rectangle {
                x: 0,
                y: 0,
                width: 300,
                height: 200,
            },
        );
        state
            .handle_command(crate::dbus::DbCommand::Maximize(win_id, true))
            .unwrap();

        let panel_id = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(
            panel_id,
            LayerEntry {
                interactive: true,
                ..top_panel_entry(30, true)
            },
        );
        // What `layer_surface_mapped` would have set with a live runtime
        // attached (see that handler's own doc for why it cannot here).
        state.layer_focus = Some(panel_id);

        state.arrange_layers();
        assert_eq!(
            state.layer_focus,
            Some(panel_id),
            "arrange_layers must not clear layer_focus"
        );

        wlr::ToplevelHandler::layer_surface_unmapped(&mut state, panel_id);
        assert_eq!(state.layer_focus, None, "unmapping must clear layer_focus");
        assert!(
            !state.layers[&panel_id].mapped,
            "unmapping must stop the entry from reserving"
        );
    }

    /// Task 8, N9: a layer surface that becomes keyboard-interactive
    /// *after* it already mapped -- an auto-hide launcher's menu opening,
    /// say -- must still take keyboard focus, even though
    /// `layer_surface_mapped`'s own take-focus branch already ran once (at
    /// map, while the surface was still non-interactive) and will not run
    /// again. Driven via `sync_layer_interactive_focus` directly, the
    /// internal bookkeeping `layer_surface_commit` calls after updating
    /// `entry.interactive` -- `layer_surface_commit` itself takes a live
    /// `&wlr::LayerSurface`, which nothing in this harness can fabricate
    /// (same limitation `arrange_layers_leaves_layer_focus_alone_and_unmap_clears_it`
    /// documents on its own).
    #[test]
    fn a_layer_surface_that_becomes_interactive_after_map_takes_focus() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let id = wlr::LayerSurfaceId::dangling_for_test();
        // Mapped, not (yet) interactive -- what `layer_surface_mapped` left
        // behind for a surface that mapped before ever asking for the
        // keyboard.
        state.layers.insert(id, top_panel_entry(30, true));
        assert_eq!(
            state.layer_focus, None,
            "must not hold focus before the flip"
        );

        // The commit that flips `keyboard_interactive()` to `true`.
        state.layers.get_mut(&id).unwrap().interactive = true;
        state.sync_layer_interactive_focus(id, false, true);

        assert_eq!(
            state.layer_focus,
            Some(id),
            "must take layer focus once it becomes interactive post-map"
        );
    }

    /// Task 8, N9: the release half -- a mapped, focused surface that
    /// flips interactive back to `false` (still mapped) must give the
    /// keyboard back up rather than hold a focus it no longer claims.
    #[test]
    fn a_layer_surface_that_stops_being_interactive_releases_focus() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let id = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(
            id,
            LayerEntry {
                interactive: true,
                ..top_panel_entry(30, true)
            },
        );
        state.layer_focus = Some(id);

        state.layers.get_mut(&id).unwrap().interactive = false;
        state.sync_layer_interactive_focus(id, true, false);

        assert_eq!(
            state.layer_focus, None,
            "must release layer focus once it stops being interactive"
        );
    }

    /// Task 8, N9: a surface that is not mapped yet must never take focus
    /// through this path, even if the flag flips -- `focus_layer_keyboard`
    /// refuses an unmapped surface for good reason (see that method's own
    /// doc), and this guard is what keeps the bookkeeping in step with it.
    #[test]
    fn an_unmapped_surface_does_not_take_focus_on_becoming_interactive() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let id = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(id, top_panel_entry(30, false));

        state.layers.get_mut(&id).unwrap().interactive = true;
        state.sync_layer_interactive_focus(id, false, true);

        assert_eq!(
            state.layer_focus, None,
            "an unmapped surface must not take layer focus"
        );
    }

    /// Task 8, N9: something else already holding layer focus must not be
    /// stolen from just because an unrelated surface also flips
    /// interactive on.
    #[test]
    fn an_already_focused_layer_is_not_stolen_from_by_another_turning_interactive() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let held = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(
            held,
            LayerEntry {
                interactive: true,
                ..top_panel_entry(30, true)
            },
        );
        state.layer_focus = Some(held);

        let other = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(other, top_panel_entry(30, true));
        state.layers.get_mut(&other).unwrap().interactive = true;
        state.sync_layer_interactive_focus(other, false, true);

        assert_eq!(
            state.layer_focus,
            Some(held),
            "must not steal focus from an already-focused layer surface"
        );
    }

    /// N6: two top-anchored exclusive panels on the same output must stack
    /// rather than both drawing at the box's own top edge -- the earlier
    /// (lower `sequence`) panel's placement base is the raw output box, the
    /// later one's is the box already shrunk by the earlier panel's own
    /// zone, so it is placed *below* the first rather than on top of it.
    #[test]
    fn usable_before_stacks_two_same_edge_panels_instead_of_overlapping() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let first = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(
            first,
            LayerEntry {
                sequence: 0,
                ..top_panel_entry(30, true)
            },
        );

        // `usable_before` for the first panel (nothing precedes it in
        // sequence order): the raw output box, unshrunk.
        assert_eq!(
            state.usable_before(0, 0).unwrap(),
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600
            },
            "the first panel's placement base must be the raw box"
        );

        // `usable_before` for a second panel (sequence 1, after the
        // first): shrunk by the first panel's own 30px zone -- this is
        // what makes `configure_layer` place it flush below the first
        // instead of drawing over it.
        assert_eq!(
            state.usable_before(0, 1).unwrap(),
            Rectangle {
                x: 0,
                y: 30,
                width: 800,
                height: 570
            },
            "the second panel's placement base must exclude the first panel's zone"
        );

        // An unmapped earlier entry must not shrink a later panel's base
        // either -- mirrors J2's "unmapped reserves nothing" for the
        // per-surface placement path, not just `arrange_layers`' own fold.
        state.layers.get_mut(&first).unwrap().mapped = false;
        assert_eq!(
            state.usable_before(0, 1).unwrap(),
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600
            },
            "an unmapped earlier entry must not shrink a later panel's placement base"
        );
    }

    /// H2: two panels each requesting a pathologically large
    /// `exclusive_zone` (well past the output's own extent -- what a
    /// hostile or buggy client can ask for) must not panic
    /// (`rect.y += exclusive` overflowing `i32` in a debug build) or wrap
    /// into a corrupted rect in release; `usable` must saturate at a sane,
    /// non-negative box instead.
    #[test]
    fn two_large_exclusive_top_panels_do_not_overflow_or_panic() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );

        let first = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(
            first,
            LayerEntry {
                sequence: 0,
                exclusive: i32::MAX,
                ..top_panel_entry(i32::MAX, true)
            },
        );
        let second = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(
            second,
            LayerEntry {
                sequence: 1,
                exclusive: i32::MAX,
                ..top_panel_entry(i32::MAX, true)
            },
        );

        state.arrange_layers();

        let usable = state.outputs[&0].usable;
        assert!(
            usable.height >= 0,
            "height must never go negative, got {usable:?}"
        );
        assert!(
            usable.width >= 0,
            "width must never go negative, got {usable:?}"
        );
        assert!(
            usable.y >= 0,
            "y must stay a sane, saturated value, got {usable:?}"
        );
    }

    /// H2: the exclusive zone is also clamped where it is captured --
    /// `new_layer_surface`/`layer_surface_commit` -- not only where it is
    /// folded, so `LayerEntry::exclusive` itself never holds a
    /// pathological value in the first place. `clamp_exclusive_zone`'s
    /// contract directly, since a client-supplied `wlr::LayerSurface` has
    /// no test constructor for `exclusive_zone()`.
    #[test]
    fn clamp_exclusive_zone_bounds_a_positive_value_to_the_outputs_extent() {
        let output = OutputSurface::new(Rectangle {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        });
        assert_eq!(
            clamp_exclusive_zone(i32::MAX, Some(&output)),
            800,
            "clamped to max(width, height)"
        );
        assert_eq!(
            clamp_exclusive_zone(30, Some(&output)),
            30,
            "a sane value passes through unchanged"
        );
        assert_eq!(
            clamp_exclusive_zone(-5, Some(&output)),
            -5,
            "a non-positive sentinel is never touched"
        );
        assert_eq!(
            clamp_exclusive_zone(i32::MAX, None),
            i32::MAX,
            "no output resolved yet: left to the saturating fold"
        );
    }

    // --- Task 20 re-review: Important-1, Minor-1 ---

    /// Important-1: click-to-focus is an explicit toplevel-focus assertion
    /// and must win over an interactive panel's held `layer_focus`, unlike
    /// the passive resyncs round 1 (correctly) left alone -- see
    /// `release_layer_focus`'s own doc for the two-clause guard this
    /// completes.
    #[test]
    fn clicking_a_window_releases_layer_focus_for_an_interactive_panel() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let id = state.window_manager.add_window(
            "app",
            "t",
            1,
            Rectangle {
                x: 100,
                y: 100,
                width: 600,
                height: 400,
            },
        );

        let panel_id = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(
            panel_id,
            LayerEntry {
                interactive: true,
                ..top_panel_entry(30, true)
            },
        );
        state.layer_focus = Some(panel_id);

        let _ = state.handle_pointer(PointerEvent::Press {
            id,
            pointer: (120, 105),
        });
        assert_eq!(
            state.layer_focus, None,
            "clicking a window must release layer_focus"
        );
        assert!(
            state.window_manager.get(id).unwrap().focused,
            "the model's own focus must have won"
        );
    }

    /// Important-1: `DbCommand::Focus` is the D-Bus-driven counterpart of a
    /// click and must release `layer_focus` the same way.
    #[test]
    fn db_command_focus_releases_layer_focus_for_an_interactive_panel() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let a = state.window_manager.add_window(
            "app",
            "t",
            1,
            Rectangle {
                x: 0,
                y: 0,
                width: 300,
                height: 200,
            },
        );
        let _b = state.window_manager.add_window(
            "app2",
            "t2",
            2,
            Rectangle {
                x: 0,
                y: 0,
                width: 300,
                height: 200,
            },
        );

        let panel_id = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(
            panel_id,
            LayerEntry {
                interactive: true,
                ..top_panel_entry(30, true)
            },
        );
        state.layer_focus = Some(panel_id);

        state
            .handle_command(crate::dbus::DbCommand::Focus(a))
            .unwrap();
        assert_eq!(
            state.layer_focus, None,
            "DbCommand::Focus must release layer_focus"
        );
        assert!(state.window_manager.get(a).unwrap().focused);
    }

    /// Round-2 re-review finding Important-2: `release_layer_focus()` ran
    /// *before* the fallible `window_manager.focus(id)?` in both
    /// `DbCommand::Focus` and `handle_pointer_press`, so a focus request
    /// naming a window that cannot actually be focused (unmapped, or --
    /// `DbCommand::Focus` is reachable straight from a D-Bus caller -- a
    /// stale wire id) still cleared `layer_focus` on its way to the early
    /// return, silently defeating an interactive panel's keyboard grab for
    /// a focus assertion that never happened. `release_layer_focus` now
    /// runs after the `?` at both sites.
    #[test]
    fn a_failing_db_command_focus_does_not_release_layer_focus() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let a = state.window_manager.add_window(
            "app",
            "t",
            1,
            Rectangle {
                x: 0,
                y: 0,
                width: 300,
                height: 200,
            },
        );
        state.window_manager.set_mapped(a, false).unwrap();

        let panel_id = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(
            panel_id,
            LayerEntry {
                interactive: true,
                ..top_panel_entry(30, true)
            },
        );
        state.layer_focus = Some(panel_id);

        assert_eq!(
            state.handle_command(crate::dbus::DbCommand::Focus(a)),
            None,
            "an unmapped window must never be focused via D-Bus"
        );
        assert_eq!(
            state.layer_focus,
            Some(panel_id),
            "a failing focus request must not release layer_focus"
        );
    }

    /// Important-1: alt-tab's per-step focus is the third explicit path
    /// named in the finding.
    #[test]
    fn alt_tab_cycling_releases_layer_focus_for_an_interactive_panel() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let _a = state.window_manager.add_window(
            "app",
            "t",
            1,
            Rectangle {
                x: 0,
                y: 0,
                width: 300,
                height: 200,
            },
        );
        let _b = state.window_manager.add_window(
            "app2",
            "t2",
            2,
            Rectangle {
                x: 0,
                y: 0,
                width: 300,
                height: 200,
            },
        );

        let panel_id = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(
            panel_id,
            LayerEntry {
                interactive: true,
                ..top_panel_entry(30, true)
            },
        );
        state.layer_focus = Some(panel_id);

        state.apply_action("cycle:alt_tab");
        assert_eq!(
            state.layer_focus, None,
            "alt-tab cycling must release layer_focus"
        );
    }

    /// Finding F9: an X11 client's `_NET_ACTIVE_WINDOW`
    /// (`xwayland_request_activate`) now runs the *same* focus-steal policy
    /// as `xdg-activation-v1`, and a token-less request never satisfies it --
    /// so an X11 activate raises an attention hint instead of taking the
    /// keyboard.
    ///
    /// This test used to assert the opposite (that the activate honored the
    /// steal, and therefore released an interactive layer surface's keyboard
    /// grab on its way through). Both halves are inverted here, and the
    /// layer-focus half is what keeps it load-bearing in the new direction:
    /// `release_layer_focus` runs only on the honored branch, so a
    /// regression back to honoring would show up as `layer_focus` being
    /// cleared -- exactly what this now forbids.
    #[test]
    fn xwayland_activate_flags_attention_and_never_steals_the_keyboard() {
        use wlr::ToplevelHandler as _;
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let other = state.window_manager.add_window(
            "other",
            "o",
            1,
            Rectangle {
                x: 0,
                y: 0,
                width: 300,
                height: 200,
            },
        );
        let win = state.window_manager.add_window(
            "app",
            "t",
            1,
            Rectangle {
                x: 0,
                y: 0,
                width: 300,
                height: 200,
            },
        );
        // `add_window` autofocuses, so `win` would be the already-focused
        // early return. Hand focus back to `other` so the request has a real
        // steal to attempt.
        state
            .window_manager
            .focus(other)
            .expect("other must be focusable");
        let sid = wlr::XwaylandSurfaceId::dangling_for_test();
        state.xwayland_windows.insert(sid, win);

        let panel_id = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(
            panel_id,
            LayerEntry {
                interactive: true,
                ..top_panel_entry(30, true)
            },
        );
        state.layer_focus = Some(panel_id);

        state.xwayland_request_activate(sid);

        assert_eq!(
            state.focused_id(),
            Some(other),
            "an X11 activate must not move focus; `_NET_ACTIVE_WINDOW` carries no seat serial"
        );
        assert!(
            state
                .window_manager
                .get(win)
                .expect("still in the model")
                .attention,
            "a refused X11 activate must raise the attention hint instead"
        );
        assert_eq!(
            state.layer_focus,
            Some(panel_id),
            "a refused activate performs no focus assertion, so it must leave layer_focus alone"
        );
    }

    /// A `cursor-shape-v1` request from a tablet tool is ignored: a stray
    /// background tablet-tool client must not repaint the shared cursor
    /// image ahead of whatever the pointer is doing. The pointer device is
    /// the control.
    #[test]
    fn a_tablet_tool_may_not_name_the_seat_cursor() {
        assert!(
            State::honors_cursor_shape_device(wlr::CursorShapeDevice::Pointer),
            "control: a pointer device names the cursor"
        );
        assert!(
            !State::honors_cursor_shape_device(wlr::CursorShapeDevice::TabletTool),
            "a tablet tool must not name the shared seat cursor"
        );
    }

    /// Finding F1 (security): `request_activate` must do nothing at all
    /// while the session is locked -- not honor, and not flag. A honored
    /// request would let a background client pick who gets the keyboard the
    /// instant the session unlocks; a hint raised behind the lock screen is
    /// one the user can neither see nor clear until then.
    ///
    /// Round-2 re-review: this test used to drive the handler with
    /// `target: None`, which returns at the `let Some(target) = target else`
    /// arm with or without the lock gate -- so it asserted nothing about the
    /// gate at all. It now redeems a **fully honorable** token (`has_seat`,
    /// requester == the focused window, target mapped and on the active
    /// workspace) against a real, bound toplevel: precisely the request that
    /// DOES move focus when unlocked, which the unlocked control at the
    /// bottom proves. Everything the handler could possibly have done is
    /// asserted against: focus, the attention bit, and the event stream.
    #[test]
    fn activation_requests_are_ignored_while_the_session_is_locked() {
        use wlr::SeatHandler as _;
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let a = state.window_manager.add_window("a", "A", 1, DEFAULT_GEO);
        let b = state.window_manager.add_window("b", "B", 2, DEFAULT_GEO);
        // Real toplevel bindings, so `request_activate`'s `window_for`
        // lookups resolve and the handler reaches its actual decision.
        let a_key = crate::wayland::ToplevelKey::for_test(1);
        let b_key = crate::wayland::ToplevelKey::for_test(2);
        state.wayland.bind(a, a_key);
        state.wayland.bind(b, b_key);
        state.window_manager.focus(a).expect("A must be focusable");

        // The token that WOULD be honored: seat-backed, minted by the
        // focused window, aimed at a mapped target on the active workspace.
        let honorable = || wlr::ActivationToken {
            has_seat: true,
            serial: 1,
            requesting_toplevel: Some(wlr::ToplevelId::dangling_nth_for_test(1)),
        };

        state.session_lock_changed(true);
        while rx.try_recv().is_ok() {}

        state.request_activate(Some(wlr::ToplevelId::dangling_nth_for_test(2)), honorable());

        assert_eq!(
            state.focused_id(),
            Some(a),
            "a locked session must not let an activation move the model's focus"
        );
        assert!(
            !state.window_manager.get(b).expect("B in model").attention,
            "the honored branch must not run while locked -- and neither may the refused one"
        );
        assert!(
            rx.try_recv().is_err(),
            "a locked activation must emit nothing at all; the shell must not see it happen"
        );

        // The refused shape too: a token with no seat and no requester would
        // take the attention branch when unlocked, and must not even do that.
        state.request_activate(
            Some(wlr::ToplevelId::dangling_nth_for_test(2)),
            wlr::ActivationToken {
                has_seat: false,
                serial: 0,
                requesting_toplevel: None,
            },
        );
        assert!(
            !state.window_manager.get(b).expect("B in model").attention,
            "a refused activation must not raise a hint the user cannot see or clear while locked"
        );
        assert!(
            rx.try_recv().is_err(),
            "the refused branch must emit nothing while locked either"
        );

        // Control: unlocked, the very same honorable token moves focus. This
        // is what makes every assertion above a claim about the LOCK rather
        // than about the token being unacceptable on its own merits.
        state.session_lock_changed(false);
        state.request_activate(Some(wlr::ToplevelId::dangling_nth_for_test(2)), honorable());
        assert_eq!(
            state.focused_id(),
            Some(b),
            "control: unlocked, this token is honored -- so the assertions above are about the lock"
        );
    }

    /// Behind the lock no client covers the desktop, or hands the focus on. It may still leave
    /// what it is in, and all of it goes again once the session is unlocked.
    // Mutation checks: leave any of the checks out; refuse the way back.
    #[test]
    fn a_client_does_not_change_the_desktop_behind_the_lock() {
        use wlr::{SeatHandler as _, ToplevelHandler as _};
        type Ask = fn(&mut State, wlr::XwaylandSurfaceId, bool);
        type Is = fn(&crate::window::Window) -> bool;
        let key = crate::wayland::ToplevelKey::for_test(1);
        let asks: [(&str, Ask, Is, bool); 5] = [
            (
                "maximize, xdg",
                |state, _, on| {
                    let key = crate::wayland::ToplevelKey::for_test(1);
                    state.reconcile_maximized(key, on);
                },
                |w| w.maximized,
                true,
            ),
            (
                "fullscreen, xdg",
                |state, _, on| {
                    let key = crate::wayland::ToplevelKey::for_test(1);
                    state.reconcile_fullscreen(key, on);
                },
                |w| w.fullscreen,
                true,
            ),
            (
                "maximize, X11",
                |state, sid, on| state.xwayland_request_maximize(sid, on),
                |w| w.maximized,
                true,
            ),
            (
                "fullscreen, X11",
                |state, sid, on| state.xwayland_request_fullscreen(sid, on),
                |w| w.fullscreen,
                true,
            ),
            (
                "minimize, X11",
                |state, sid, on| state.xwayland_request_minimize(sid, on),
                |w| w.minimized,
                false,
            ),
        ];
        for (name, ask, is, leaves) in asks {
            let (mut state, _rx) = state_with_output(1000, 800);
            state.window_manager.add_window("b", "B", 2, DEFAULT_GEO);
            state.new_toplevel(key, "a", "A", 1);
            let id = state.wayland.window_for(key).unwrap();
            let sid = wlr::XwaylandSurfaceId::dangling_for_test();
            state.xwayland_windows.insert(sid, id);
            state.window_manager.focus(id).unwrap();
            let is_so = |state: &State| is(state.window_manager.get(id).unwrap());

            state.session_lock_changed(true);
            ask(&mut state, sid, true);
            assert!(!is_so(&state), "{name}");
            assert_eq!(state.focused_id(), Some(id), "{name}");
            state.session_lock_changed(false);
            ask(&mut state, sid, true);
            assert!(is_so(&state), "{name}, unlocked");
            state.session_lock_changed(true);
            ask(&mut state, sid, false);
            assert_eq!(is_so(&state), !leaves, "{name}, back");
        }
    }

    /// The user finds the window that they were in as they left it, also among several that
    /// have opened since, and wherever the focus does not raise. Without one, the first that
    /// opens has the keyboard.
    // Mutation checks: do not give the focus back; do not raise; do so without a lock.
    #[test]
    fn a_window_that_opens_behind_the_lock_leaves_the_focus_where_it_was() {
        use wlr::SeatHandler as _;
        for (raises, had_one) in [(true, true), (false, true), (false, false)] {
            let (mut state, _rx) = state_with_output(1000, 800);
            state.config.behavior.raise_on_focus = raises;
            let open = |state: &mut State, n: u64| {
                let key = crate::wayland::ToplevelKey::for_test(n);
                state.new_toplevel(key, "a", "A", 1);
                state.wayland.window_for(key).unwrap()
            };
            let before = had_one.then(|| open(&mut state, 1));
            state.session_lock_changed(true);
            let first = open(&mut state, 2);
            open(&mut state, 3);
            let expected = before.unwrap_or(first);
            for locked in [true, false] {
                state.session_lock_changed(locked);
                let top = state.window_manager.painted_windows().next().unwrap().id;
                assert_eq!(state.focused_id(), Some(expected), "{raises}, {locked}");
                assert_eq!(top, expected, "{raises}, {locked}");
            }
            let last = open(&mut state, 4);
            assert_eq!(state.focused_id(), Some(last), "control");
        }
    }

    /// Where the focus does not raise, the title bar and the taskbar entry of a window bring
    /// it forward all the same. A click into its content only gives it the keyboard.
    // Mutation checks: raise nowhere; raise at any press.
    #[test]
    fn a_title_bar_and_a_taskbar_entry_raise_whatever_the_focus_does() {
        let below = Rectangle {
            x: 100,
            y: 100,
            width: 400,
            height: 300,
        };
        let above = Rectangle {
            x: 200,
            y: 200,
            ..below
        };
        let content = (110, 300);
        let title = (120, 110);
        for raises in [true, false] {
            let (mut state, _rx) = state_with_output(1000, 800);
            state.config.behavior.raise_on_focus = raises;
            let [first, second] = [(1, below), (2, above)].map(|(n, at)| {
                let key = crate::wayland::ToplevelKey::for_test(n);
                state.new_toplevel(key, "a", "A", 1);
                let id = state.wayland.window_for(key).unwrap();
                state.window_manager.set_geometry(id, at);
                id
            });
            let top = |state: &State| state.window_manager.painted_windows().next().unwrap().id;
            let reset = |state: &mut State| {
                state.window_manager.focus(second).unwrap();
                state.raise(second);
            };
            let press = |state: &mut State, pointer| {
                state.handle_pointer(PointerEvent::Press { id: first, pointer });
                state.handle_pointer(PointerEvent::Release { pointer });
                assert_eq!(state.focused_id(), Some(first), "{raises}");
            };
            reset(&mut state);
            press(&mut state, content);
            assert_eq!(top(&state) == first, raises, "into the content");
            // Also of the one that has the keyboard already.
            press(&mut state, title);
            assert_eq!(top(&state), first, "{raises}, by the title bar");
            reset(&mut state);
            state.handle_command(crate::dbus::DbCommand::Focus(first));
            assert_eq!(top(&state), first, "{raises}, by the taskbar");
        }
    }

    /// A switch by the keys brings the window forward that it ends on, whatever the focus does,
    /// and leaves those on the way there where they were.
    // Mutation checks: raise nowhere; do not stack anew where the focus raises; raise the chosen
    // one though another one has the focus; not at a reload.
    #[test]
    fn a_switch_raises_only_the_window_that_it_ends_on() {
        for (raises, is_reload) in [(true, false), (false, false), (true, true), (false, true)] {
            let (mut state, _rx) = state_with_output(1000, 800);
            state.config.behavior.raise_on_focus = raises;
            let [a, b, c, d] = [1, 2, 3, 4].map(|n| {
                let key = crate::wayland::ToplevelKey::for_test(n);
                state.new_toplevel(key, "a", "A", 1);
                let id = state.wayland.window_for(key).unwrap();
                state.raise(id);
                id
            });
            let painted = |state: &State| {
                let all = state.window_manager.painted_windows();
                all.map(|window| window.id).collect::<Vec<_>>()
            };
            let cycle = |state: &mut State| state.apply_action("cycle:alt_tab").unwrap();
            let end = |state: &mut State| {
                if is_reload {
                    let mut cfg = state.config.clone();
                    cfg.workspace_names.push("another".into());
                    state.apply_config(cfg);
                } else {
                    state.end_alt_tab();
                }
            };
            assert_eq!(painted(&state), [d, c, b, a]);
            cycle(&mut state);
            cycle(&mut state);
            assert_eq!(state.focused_id(), Some(b));
            end(&mut state);
            assert_eq!(painted(&state), [b, d, c, a], "{raises} {is_reload}");

            // The keyboard went elsewhere before the keys were let go of.
            cycle(&mut state);
            assert_eq!(state.focused_id(), Some(d));
            state.window_manager.focus(a).unwrap();
            end(&mut state);
            let top = if raises { a } else { b };
            assert_eq!(painted(&state)[0], top, "{raises} {is_reload}");
        }
    }

    /// Where the focus does not raise, the window with the keyboard may be below others. What
    /// opens behind the lock goes below the one on top, and no other window moves.
    // Mutation checks: raise the one with the keyboard, or only the one on top; leave the new one
    // on top, or below the one with the keyboard.
    #[test]
    fn a_window_that_opens_behind_the_lock_goes_below_the_one_on_top() {
        use wlr::SeatHandler as _;
        let (mut state, _rx) = state_with_output(1000, 800);
        state.config.behavior.raise_on_focus = false;
        let [below, keyboard, top, hidden] = [1, 2, 3, 4].map(|n| {
            let key = crate::wayland::ToplevelKey::for_test(n);
            state.new_toplevel(key, "a", "A", 1);
            state.wayland.window_for(key).unwrap()
        });
        state.window_manager.set_minimized(hidden, true);
        state.window_manager.focus(keyboard).unwrap();
        state.session_lock_changed(true);
        let [first, second] = [5, 6].map(|n| {
            let key = crate::wayland::ToplevelKey::for_test(n);
            state.new_toplevel(key, "a", "A", 1);
            state.wayland.window_for(key).unwrap()
        });
        state.session_lock_changed(false);
        assert_eq!(state.focused_id(), Some(keyboard));
        state.window_manager.set_minimized(hidden, false);
        let painted: Vec<_> = state.window_manager.painted_windows().collect();
        let painted: Vec<_> = painted.iter().map(|w| w.id).collect();
        assert_eq!(painted, [hidden, top, second, first, keyboard, below]);
    }

    /// Finding F1, the Xwayland half: `_NET_ACTIVE_WINDOW` is gated on the
    /// lock for exactly the same reason, and by the same early return.
    ///
    /// The control at the bottom is the attention branch rather than a focus
    /// move, because an X11 activate never steals (finding F9) -- raising the
    /// hint is the whole of what this handler can do, so it is the whole of
    /// what the lock has to suppress.
    #[test]
    fn xwayland_activate_requests_are_ignored_while_the_session_is_locked() {
        use wlr::{SeatHandler as _, ToplevelHandler as _};
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let a = state.window_manager.add_window("a", "A", 1, DEFAULT_GEO);
        let b = state.window_manager.add_window("b", "B", 2, DEFAULT_GEO);
        let sid = wlr::XwaylandSurfaceId::dangling_for_test();
        state.xwayland_windows.insert(sid, b);
        state.window_manager.focus(a).expect("A must be focusable");

        state.session_lock_changed(true);
        while rx.try_recv().is_ok() {}

        state.xwayland_request_activate(sid);

        assert_eq!(
            state.focused_id(),
            Some(a),
            "a locked X11 activate must not move focus"
        );
        assert!(
            !state.window_manager.get(b).expect("B in model").attention,
            "a locked X11 activate must not raise an attention hint either"
        );
        assert!(
            rx.try_recv().is_err(),
            "a locked X11 activate must emit nothing at all"
        );

        // Control: unlocked, the same request does reach the refusal branch
        // and flags B -- so the assertions above are about the lock.
        state.session_lock_changed(false);
        state.xwayland_request_activate(sid);
        assert!(
            state.window_manager.get(b).expect("B in model").attention,
            "control: unlocked, an X11 activate flags attention"
        );
    }

    /// Round-2 re-review (F1's security class): click-to-focus is a model
    /// mutation and must not run while the session is locked. Without the
    /// gate, a press routed at a window hidden behind the lock screen moved
    /// the model's focus -- choosing who receives the keyboard on unlock --
    /// and cleared that window's attention hint on the way through.
    #[test]
    fn a_pointer_press_does_not_move_focus_while_the_session_is_locked() {
        use wlr::SeatHandler as _;
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let a = state.window_manager.add_window("a", "A", 1, DEFAULT_GEO);
        let b = state.window_manager.add_window("b", "B", 2, DEFAULT_GEO);
        state.window_manager.focus(a).expect("A must be focusable");
        state.window_manager.set_attention(b, true).expect("flag B");
        // A point inside B's frame, so the press has a real target.
        let inside_b = (DEFAULT_GEO.x + 5, DEFAULT_GEO.y + DEFAULT_GEO.height / 2);

        state.session_lock_changed(true);
        while rx.try_recv().is_ok() {}

        state.handle_pointer(PointerEvent::Press {
            id: b,
            pointer: inside_b,
        });

        assert_eq!(
            state.focused_id(),
            Some(a),
            "a click behind the lock screen must not move focus"
        );
        assert!(
            state.window_manager.get(b).expect("B in model").attention,
            "a click behind the lock screen must not clear an attention hint either"
        );
        assert!(
            rx.try_recv().is_err(),
            "a locked pointer press must emit nothing at all"
        );

        // Control: unlocked, the very same press does focus B and answers
        // its hint -- so the assertions above are about the lock.
        state.session_lock_changed(false);
        state.handle_pointer(PointerEvent::Press {
            id: b,
            pointer: inside_b,
        });
        assert_eq!(
            state.focused_id(),
            Some(b),
            "control: unlocked, the press focuses B"
        );
        assert!(
            !state.window_manager.get(b).expect("B in model").attention,
            "control: unlocked, focusing B answers its attention hint"
        );
    }

    /// Finding F6: an attention hint must never be raised on a target
    /// `WindowManager::focus` can never clear -- and `focus` refuses an
    /// unmapped window outright, so such a hint would stick forever.
    #[test]
    fn attention_is_not_raised_on_an_unmapped_target() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        let id = state.window_manager.add_window("app", "t", 1, DEFAULT_GEO);
        state.window_manager.set_mapped(id, false);

        state.raise_attention_if_answerable(id);
        assert!(
            !state
                .window_manager
                .get(id)
                .expect("still in the model")
                .attention,
            "an unmapped target must not be flagged: nothing could ever clear the hint"
        );

        // Control, so this is not passing because flagging is broken outright.
        state.window_manager.set_mapped(id, true);
        state.raise_attention_if_answerable(id);
        assert!(
            state
                .window_manager
                .get(id)
                .expect("still in the model")
                .attention
        );
    }

    /// Finding F6, second half: restoring a minimized window is the user
    /// attending to it, so it answers an attention hint even when the
    /// restore does not move focus. `focus` clears the hint, but a restore
    /// on a *background* window (the taskbar's ordinary un-minimize) never
    /// calls it.
    #[test]
    fn restoring_a_minimized_window_clears_its_attention_hint() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let flagged = state.window_manager.add_window("a", "A", 1, DEFAULT_GEO);
        let keeper = state.window_manager.add_window("b", "B", 2, DEFAULT_GEO);
        state
            .set_minimized_and_reconcile(flagged, true)
            .expect("minimize");
        state
            .window_manager
            .focus(keeper)
            .expect("B takes the keyboard");
        state
            .window_manager
            .set_attention(flagged, true)
            .expect("flagged");
        while rx.try_recv().is_ok() {}

        state
            .set_minimized_and_reconcile(flagged, false)
            .expect("restore");

        assert!(
            !state
                .window_manager
                .get(flagged)
                .expect("still in the model")
                .attention,
            "restoring a flagged window must clear its attention hint"
        );
        assert_eq!(
            state.focused_id(),
            Some(keeper),
            "the restore must not have moved focus"
        );
        assert!(
            rx.try_iter().any(|e| matches!(
                e.event,
                Event::WindowUpdated { id, ref update } if id == flagged && update.attention == Some(false)
            )),
            "the clear must reach the shell as an event, not just the model"
        );
    }

    /// Finding F14: switching to a workspace whose focused window is flagged
    /// clears the hint. That window already holds its workspace's focus
    /// pointer, so the switch never calls `focus` on it -- which is what let
    /// exactly the case `focus`'s already-focused branch exists for keep its
    /// hint after the user came and looked right at it.
    #[test]
    fn switching_to_a_workspace_clears_its_focused_window_s_attention() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let here = state.window_manager.add_window("here", "H", 1, DEFAULT_GEO);
        let there = state
            .window_manager
            .add_window("there", "T", 2, DEFAULT_GEO);
        state
            .window_manager
            .set_workspace(there, 1)
            .expect("move to workspace 1");
        state
            .window_manager
            .focus(there)
            .expect("focus it on its own workspace");
        state.switch_workspace(0).expect("back to workspace 0");
        state
            .window_manager
            .focus(here)
            .expect("H holds workspace 0");
        state
            .window_manager
            .set_attention(there, true)
            .expect("flag the off-workspace window");

        state.switch_workspace(1).expect("switch to workspace 1");

        assert_eq!(
            state.focused_id(),
            Some(there),
            "T must be workspace 1's focused window"
        );
        assert!(
            !state
                .window_manager
                .get(there)
                .expect("still in the model")
                .attention,
            "arriving on the workspace answers the hint on its focused window"
        );
    }

    /// Minor-1: `arrange_layers` must reconfigure every mapped panel on
    /// every pass, not only the one whose own commit triggered it --
    /// otherwise a panel whose placement input changed for a reason other
    /// than its own commit (another panel's zone growing or shrinking,
    /// unmapping, or -- as reproduced here -- the output itself resizing)
    /// keeps the stale position it was last configured with until its own
    /// next commit happens to come along.
    ///
    /// `wlr::LayerSurfaceId::dangling_for_test()` is the only synthetic id
    /// this crate exposes, so a unit test cannot hold two distinct live
    /// `LayerEntry`s at once the way a real two-panel scenario would --
    /// see `usable_before_stacks_two_same_edge_panels_instead_of_overlapping`,
    /// which works around the identical limitation the same way. This test
    /// instead reproduces the single-panel case of the same mechanism: an
    /// output resize (`create_output` again -- what `OutputHandler::
    /// new_output` does on a real mode change) moves the panel's placement
    /// input with no layer-side event, real or simulated, in between, and
    /// only `arrange_layers`'s own unconditional reconfigure loop notices.
    #[test]
    fn arrange_layers_reconfigures_every_mapped_panel_even_without_its_own_commit() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let id = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(id, top_panel_entry(30, true));

        state.arrange_layers();
        let first_placement = state.layers[&id].last_configured;
        assert_eq!(
            first_placement,
            Some((800, 30, 0, 0)),
            "the initial arrange must record a placement"
        );

        // Nothing calls `configure_layer` or `layer_surface_commit` for
        // this entry between the two arranges -- an output mode change
        // (`create_output` again, standing in for `OutputHandler::
        // new_output` re-recording a resized output's box) moves this
        // panel's placement input with no layer-side event of any kind,
        // real or simulated, in between.
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 640,
                height: 480,
            },
        );
        state.arrange_layers();
        let second_placement = state.layers[&id].last_configured;
        assert_ne!(
            second_placement, first_placement,
            "arrange_layers must reconfigure a panel with no commit of its own"
        );
        assert_eq!(second_placement, Some((640, 30, 0, 0)));
    }

    /// Minor-1's other half: an `arrange_layers` pass that changes nothing
    /// about a panel's placement must not touch `last_configured` at all
    /// -- this is the M4-storm-class guard `configure_layer` itself now
    /// provides, proven here at the `arrange_layers` call site rather than
    /// `configure_layer` directly.
    #[test]
    fn arrange_layers_does_not_reconfigure_an_unchanged_panel() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let id = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(id, top_panel_entry(30, true));

        state.arrange_layers();
        let placement = state.layers[&id].last_configured;

        state.arrange_layers();
        assert_eq!(
            state.layers[&id].last_configured, placement,
            "an unchanged panel's placement must not be re-recorded"
        );
    }

    // --- Final review C1: wallpaper / background lowering order ---

    /// C1's regression guard. The scene's actual stacking order is not
    /// observable -- `wlr` exposes no z-query, and `BufferId`/`RectId` have
    /// no synthetic constructor -- so what is pinned is the thing that was
    /// wrong: the *order* of the lower calls `sync_wallpaper_nodes` issues.
    /// `lower_*_to_bottom` gives the bottom to whichever node was lowered
    /// last, so the background rect must come last or it sits on top of the
    /// wallpaper and the wallpaper is never seen (which is exactly what
    /// shipped).
    #[test]
    fn the_background_rect_is_lowered_after_every_wallpaper_node() {
        assert_eq!(
            wallpaper_lower_plan(1, true),
            vec![LowerStep::Wallpaper(0), LowerStep::Background],
            "one output: the background must be lowered last"
        );
        assert_eq!(
            wallpaper_lower_plan(3, true),
            vec![
                LowerStep::Wallpaper(0),
                LowerStep::Wallpaper(1),
                LowerStep::Wallpaper(2),
                LowerStep::Background,
            ],
            "multi-output: still exactly one background lower, still last"
        );
        assert_eq!(
            wallpaper_lower_plan(3, true).last(),
            Some(&LowerStep::Background),
            "the contract in one line: last call wins the bottom, and it must be the background"
        );
    }

    /// The two degenerate inputs. Nothing created means nothing to restack
    /// (existing nodes are already correctly ordered, and re-lowering the
    /// background every idempotent re-sync would be pure churn); no
    /// background rect at all -- every model-only build, and the window
    /// between `State::new` and `set_background` -- still lowers the
    /// wallpaper nodes it made.
    #[test]
    fn the_lower_plan_is_empty_when_nothing_was_created() {
        assert_eq!(wallpaper_lower_plan(0, true), Vec::new());
        assert_eq!(wallpaper_lower_plan(0, false), Vec::new());
        assert_eq!(
            wallpaper_lower_plan(2, false),
            vec![LowerStep::Wallpaper(0), LowerStep::Wallpaper(1)],
            "no background rect to lower, but the new nodes still get lowered"
        );
    }

    // --- Final review I3: per-axis layer placement ---

    /// The panel case, unchanged by I3: `TOP | LEFT | RIGHT`, desired
    /// `(800, 30)` -- both horizontal edges anchored so the width spans the
    /// box, one vertical edge anchored so the height is the client's 30 and
    /// it sits flush against the top.
    #[test]
    fn a_top_anchored_panel_still_spans_the_box_at_its_desired_thickness() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let id = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(id, top_panel_entry(30, true));
        state.configure_layer(id);
        assert_eq!(state.layers[&id].last_configured, Some((800, 30, 0, 0)));
    }

    /// I3, first half: a corner-anchored notification (`TOP | RIGHT`,
    /// 300x100 -- the shape every notification daemon uses) must get *its
    /// own* width, flush into the top-right corner. The shipped rule keyed
    /// the whole placement on `a.top != a.bottom` and stretched it across
    /// the full 800px output width, discarding `desired_size` outright.
    #[test]
    fn a_corner_anchored_layer_surface_keeps_its_desired_size() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let id = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(
            id,
            LayerEntry {
                output: 0,
                sequence: 0,
                layer: wlr::Layer::Top,
                anchor: wlr::Anchor {
                    top: true,
                    right: true,
                    left: false,
                    bottom: false,
                },
                exclusive: 0,
                size: (300, 100),
                interactive: false,
                mapped: true,
                last_configured: None,
                margin: (0, 0, 0, 0),
            },
        );
        state.configure_layer(id);
        assert_eq!(
            state.layers[&id].last_configured,
            Some((300, 100, 500, 0)),
            "300x100 flush into the top-right corner (x = 800 - 300), not stretched to 800 wide"
        );
    }

    // --- Task 7: N7 (`compute_layer_placement`), N8 (margin plumbing),
    // N11 (skip-hidden maximized re-sync) ---

    /// N7, via the pure function the brief asks for directly: a corner
    /// anchored panel (`TOP | LEFT`, anchored to exactly one edge on each
    /// axis, neither one spanning) keeps its own desired width rather than
    /// spanning the full output -- `compute_layer_placement` answering the
    /// same as `configure_layer` did, just without a live runtime or a
    /// `last_configured` side effect.
    #[test]
    fn a_corner_anchored_panel_keeps_its_desired_width() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        // top+left anchored (a corner), desired 200x30: width must be 200, not 800.
        state.layers.insert(
            wlr::LayerSurfaceId::dangling_for_test(),
            LayerEntry {
                output: 0,
                sequence: 0,
                layer: wlr::Layer::Top,
                anchor: wlr::Anchor {
                    top: true,
                    left: true,
                    right: false,
                    bottom: false,
                },
                exclusive: 0,
                size: (200, 30),
                interactive: false,
                mapped: true,
                last_configured: None,
                margin: (0, 0, 0, 0),
            },
        );
        let placed = state.compute_layer_placement(wlr::LayerSurfaceId::dangling_for_test());
        assert_eq!(placed.map(|(w, _h, _x, _y)| w), Some(200));
    }

    /// N7/exclusive-edge: tightened `fold_exclusive_zone` against wlroots'
    /// own `wlr_layer_surface_v1_get_exclusive_edge` -- a corner-anchored
    /// panel (`TOP | LEFT`, anchored to exactly one edge on *each* axis,
    /// spanning neither) has no exclusive edge at all per that rule, even
    /// with a positive `exclusive_zone`. The old `anchor.top !=
    /// anchor.bottom` check folded it as a full-width top panel regardless
    /// of `left`/`right`, reserving space the surface never actually spans
    /// edge-to-edge.
    #[test]
    fn a_corner_anchored_exclusive_zone_reserves_nothing() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        state.layers.insert(
            wlr::LayerSurfaceId::dangling_for_test(),
            LayerEntry {
                output: 0,
                sequence: 0,
                layer: wlr::Layer::Top,
                anchor: wlr::Anchor {
                    top: true,
                    left: true,
                    right: false,
                    bottom: false,
                },
                exclusive: 30,
                size: (200, 30),
                interactive: false,
                mapped: true,
                last_configured: None,
                margin: (0, 0, 0, 0),
            },
        );
        state.arrange_layers();
        assert_eq!(
            state.outputs[&0].usable,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600
            },
            "a corner anchor spans neither axis, so wlroots' own rule assigns it no exclusive edge at all"
        );
    }

    #[test]
    fn a_layer_margin_insets_anchored_edges_and_widens_the_reservation() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        // A bottom bar spanning the width, inset 8 from the bottom and 10/20
        // from the sides; the top margin (on an unanchored edge) is ignored.
        let id = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(
            id,
            LayerEntry {
                anchor: wlr::Anchor {
                    top: false,
                    left: true,
                    right: true,
                    bottom: true,
                },
                exclusive: 28,
                size: (0, 28),
                mapped: true,
                margin: (99, 20, 8, 10),
                ..top_panel_entry(28, true)
            },
        );
        assert_eq!(
            state.compute_layer_placement(id),
            Some((770, 28, 10, 564)),
            "x = left margin, width = output - left - right, y = 600 - 8 - 28"
        );
        state.arrange_layers();
        assert_eq!(
            state.outputs[&0].usable,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 564,
            },
            "windows keep clear of the zone plus the bar's bottom margin"
        );
    }

    #[test]
    fn a_negative_layer_margin_reserves_nothing_extra_and_huge_ones_are_clamped() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let output = &state.outputs[&0];
        let margin = wlr::LayerMargin {
            top: i32::MIN,
            right: i32::MAX,
            bottom: -5,
            left: 3,
        };
        assert_eq!(
            clamp_margin(margin, Some(output)),
            (-800, 800, -5, 3),
            "margins are bounded by the output's larger side"
        );
        let anchor = wlr::Anchor {
            top: true,
            left: true,
            right: true,
            bottom: false,
        };
        let rect = Rectangle {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        };
        assert_eq!(
            fold_exclusive_zone(rect, anchor, 30, (-5, 0, 0, 0)).y,
            30,
            "a negative margin does not shrink the reservation below the zone"
        );
        assert_eq!(
            fold_exclusive_zone(rect, anchor, 0, (40, 0, 0, 0)),
            rect,
            "no zone, no reservation, whatever the margin"
        );
    }

    /// Review fix (post-2f04984, Major finding): a single-edge-only anchor
    /// -- e.g. `ANCHOR_TOP` alone, no `left`/`right` at all -- is a
    /// distinct, spec-legal shape from both the corner case above and the
    /// edge-plus-both-perpendicular case `top_panel_entry` already covers.
    /// The wlr-layer-shell spec (`set_exclusive_zone`) is explicit that a
    /// positive exclusive zone is meaningful for "one edge" *or* "an edge
    /// and both perpendicular edges" -- both must reserve. WLCS's own
    /// conformance test (`is_positioned_to_accommodate_other_surfaces_
    /// exclusive_zone`) anchors `ANCHOR_TOP` alone with `exclusive_zone =
    /// 12` and asserts the reservation happens. The realignment toward
    /// wlroots' `get_exclusive_edge` in this same commit over-corrected:
    /// every arm of the rewritten `fold_exclusive_zone` required *both*
    /// perpendicular edges, so this single-edge shape fell through every
    /// `if`/`else if` and reserved nothing -- a real, silent regression
    /// (the corner test above and every pre-existing exclusive-zone test
    /// use `TOP | LEFT | RIGHT`, so none of them caught it).
    #[test]
    fn a_single_edge_only_anchor_still_reserves_its_exclusive_zone() {
        let (tx, _rx) = crossbeam_channel::unbounded();

        let mut top = State::new(icedtea_registry_schema::default_config(), tx.clone());
        top.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        top.layers.insert(
            wlr::LayerSurfaceId::dangling_for_test(),
            LayerEntry {
                output: 0,
                sequence: 0,
                layer: wlr::Layer::Top,
                anchor: wlr::Anchor {
                    top: true,
                    left: false,
                    right: false,
                    bottom: false,
                },
                exclusive: 12,
                size: (0, 12),
                interactive: false,
                mapped: true,
                last_configured: None,
                margin: (0, 0, 0, 0),
            },
        );
        top.arrange_layers();
        assert_eq!(
            top.outputs[&0].usable,
            Rectangle {
                x: 0,
                y: 12,
                width: 800,
                height: 588
            },
            "ANCHOR_TOP alone with a positive exclusive_zone must reserve at the top (WLCS conformance shape)"
        );

        let mut bottom = State::new(icedtea_registry_schema::default_config(), tx.clone());
        bottom.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        bottom.layers.insert(
            wlr::LayerSurfaceId::dangling_for_test(),
            LayerEntry {
                output: 0,
                sequence: 0,
                layer: wlr::Layer::Top,
                anchor: wlr::Anchor {
                    top: false,
                    left: false,
                    right: false,
                    bottom: true,
                },
                exclusive: 12,
                size: (0, 12),
                interactive: false,
                mapped: true,
                last_configured: None,
                margin: (0, 0, 0, 0),
            },
        );
        bottom.arrange_layers();
        assert_eq!(
            bottom.outputs[&0].usable,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 588
            },
            "ANCHOR_BOTTOM alone with a positive exclusive_zone must reserve at the bottom"
        );

        let mut left = State::new(icedtea_registry_schema::default_config(), tx.clone());
        left.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        left.layers.insert(
            wlr::LayerSurfaceId::dangling_for_test(),
            LayerEntry {
                output: 0,
                sequence: 0,
                layer: wlr::Layer::Top,
                anchor: wlr::Anchor {
                    top: false,
                    left: true,
                    right: false,
                    bottom: false,
                },
                exclusive: 12,
                size: (12, 0),
                interactive: false,
                mapped: true,
                last_configured: None,
                margin: (0, 0, 0, 0),
            },
        );
        left.arrange_layers();
        assert_eq!(
            left.outputs[&0].usable,
            Rectangle {
                x: 12,
                y: 0,
                width: 788,
                height: 600
            },
            "ANCHOR_LEFT alone with a positive exclusive_zone must reserve at the left"
        );

        let mut right = State::new(icedtea_registry_schema::default_config(), tx);
        right.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        right.layers.insert(
            wlr::LayerSurfaceId::dangling_for_test(),
            LayerEntry {
                output: 0,
                sequence: 0,
                layer: wlr::Layer::Top,
                anchor: wlr::Anchor {
                    top: false,
                    left: false,
                    right: true,
                    bottom: false,
                },
                exclusive: 12,
                size: (12, 0),
                interactive: false,
                mapped: true,
                last_configured: None,
                margin: (0, 0, 0, 0),
            },
        );
        right.arrange_layers();
        assert_eq!(
            right.outputs[&0].usable,
            Rectangle {
                x: 0,
                y: 0,
                width: 788,
                height: 600
            },
            "ANCHOR_RIGHT alone with a positive exclusive_zone must reserve at the right"
        );
    }

    /// The bar is gone while a fullscreen window is on its output and to be seen,
    /// if that is wanted; nothing but the bar.
    // Mutation check: ignore the setting, the output, the layer or the room it takes,
    // or the workspace.
    #[test]
    fn a_fullscreen_window_hides_the_bar_of_its_output() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        let output = |x| Rectangle {
            x,
            y: 0,
            width: 800,
            height: 600,
        };
        state.create_output(0, output(0));
        state.create_output(1, output(800));
        let bar = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(bar, top_panel_entry(30, true));
        state.arrange_layers();
        let shown = HashSet::new();
        let hidden = HashSet::from([bar]);
        let window = Rectangle {
            x: 100,
            y: 100,
            width: 300,
            height: 200,
        };
        let first = state.window_manager.add_window("a", "a", 1, window);
        state.emit_pending();
        assert_eq!(state.hidden_bars, shown);

        state.apply_action("fullscreen").unwrap();
        assert_eq!(state.hidden_bars, hidden);
        type Change = fn(&mut LayerEntry);
        let others: [(&str, Change); 3] = [
            ("another output's", |entry| entry.output = 1),
            ("above the windows", |entry| {
                entry.layer = wlr::Layer::Overlay
            }),
            ("takes no room", |entry| entry.exclusive = 0),
        ];
        for (what, change) in others {
            change(state.layers.get_mut(&bar).unwrap());
            state.emit_pending();
            assert_eq!(state.hidden_bars, shown, "{what}");
            state.layers.insert(bar, top_panel_entry(30, true));
            state.emit_pending();
            assert_eq!(state.hidden_bars, hidden);
        }
        state.apply_action("fullscreen").unwrap();
        assert_eq!(state.hidden_bars, shown, "it left fullscreen");

        state.apply_action("fullscreen").unwrap();
        state.apply_action("workspace:2").unwrap();
        assert_eq!(state.hidden_bars, shown, "another workspace");
        state.apply_action("workspace:1").unwrap();
        assert_eq!(state.hidden_bars, hidden);

        let mut config = state.config.clone();
        config.behavior.hide_bar_on_fullscreen = false;
        state.apply_reloaded_config(config.clone());
        state.emit_pending();
        assert_eq!(state.hidden_bars, shown, "not wanted");
        config.behavior.hide_bar_on_fullscreen = true;
        state.apply_reloaded_config(config);
        state.emit_pending();
        assert_eq!(state.hidden_bars, hidden);

        state.forget_window(first);
        state.emit_pending();
        assert_eq!(state.hidden_bars, shown, "the window is gone");
    }

    /// The topmost window of an output decides on its bar, as it is painted and not as
    /// it has the focus, whichever process it is of. Dialogs of X11 windows are tested
    /// in `tests/xwayland.rs`.
    // Mutation check: go by the focus, by the process or by any fullscreen window, or
    // leave out the output.
    #[test]
    fn the_topmost_window_decides_on_the_bar() {
        const LEFT: i32 = 100;
        const RIGHT: i32 = 900;
        // The process of the window over a fullscreen one of process 1 on the left, where
        // it is, and whether it hides the bars of the left and the right.
        let cases = [
            ("another program's", 2, LEFT, [false, false]),
            ("its own", 1, LEFT, [false, false]),
            ("its own on the other output", 1, RIGHT, [true, false]),
            ("another's on the other output", 2, RIGHT, [true, false]),
        ];
        for raises in [true, false] {
            for (what, pid, x, expected) in cases {
                let what = format!("{what}, raises: {raises}");
                let (tx, _rx) = crossbeam_channel::unbounded();
                let mut config = icedtea_registry_schema::default_config();
                config.behavior.raise_on_focus = raises;
                let mut state = State::new(config, tx);
                for output in [0, 1] {
                    let area = Rectangle {
                        x: output * 800,
                        y: 0,
                        width: 800,
                        height: 600,
                    };
                    state.create_output(output.unsigned_abs(), area);
                }
                // There is one id for tests, so the right bar is only asked about.
                let bar = wlr::LayerSurfaceId::dangling_for_test();
                state.layers.insert(bar, top_panel_entry(30, true));
                state.arrange_layers();
                let hides = |state: &mut State| {
                    let left = state.hidden_bars.contains(&bar);
                    state.layers.get_mut(&bar).unwrap().output = 1;
                    let right = state.bars_to_hide().contains(&bar);
                    state.layers.get_mut(&bar).unwrap().output = 0;
                    [left, right]
                };
                let at = |x| Rectangle {
                    x,
                    y: 100,
                    width: 300,
                    height: 200,
                };
                let below = state.window_manager.add_window("a", "a", 1, at(LEFT));
                let key = crate::wayland::ToplevelKey::for_test;
                state.wayland.bind(below, key(1));
                state.apply_action("fullscreen").unwrap();
                let above = state.window_manager.add_window("b", "b", pid, at(x));
                state.wayland.bind(above, key(2));
                state.sync_window_to_scene(above);
                state.emit_pending();
                assert_eq!(hides(&mut state), expected, "{what}");
                let covers = |state: &State, id| {
                    let window = state.window_manager.get(id).unwrap();
                    [0, 1].map(|output| state.covers(window, output))
                };
                assert_eq!(covers(&state, below), [true, false], "{what}");
                assert_eq!(covers(&state, above), [false, false], "{what}");

                // The one below gets the focus, and comes up only if that raises it.
                let _ = state.window_manager.focus(below);
                state.emit_pending();
                state.sync_window_to_scene(below);
                let is_up = if raises { [true, false] } else { expected };
                assert_eq!(hides(&mut state), is_up, "{what}, focused below");
                let _ = state.window_manager.focus(above);
                state.sync_window_to_scene(above);
                assert_eq!(hides(&mut state), expected, "{what}, focused again");

                state.window_manager.set_minimized(above, true);
                state.emit_pending();
                assert_eq!(hides(&mut state), [true, false], "{what}, minimized");
                state.window_manager.set_minimized(below, true);
                assert_eq!(covers(&state, below), [false, false], "{what}, minimized");
            }
        }
    }

    /// A maximized window that is minimized, or on another workspace, follows as well: nothing
    /// lays it out when it is shown again.
    #[test]
    fn a_hidden_maximized_window_follows_its_output() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.config.appearance.snap_gap = 0;
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );

        // A maximized, minimized window on the active workspace (0).
        let minimized_id = state.window_manager.add_window(
            "app",
            "t",
            1,
            Rectangle {
                x: 0,
                y: 0,
                width: 300,
                height: 200,
            },
        );
        state
            .window_manager
            .set_maximized(minimized_id, true)
            .unwrap();
        state
            .window_manager
            .set_minimized(minimized_id, true)
            .unwrap();

        // A maximized window on workspace 1, while workspace 0 stays active.
        let other_ws_id = state.window_manager.add_window(
            "app2",
            "t2",
            2,
            Rectangle {
                x: 0,
                y: 0,
                width: 300,
                height: 200,
            },
        );
        state.window_manager.set_workspace(other_ws_id, 1).unwrap();
        state
            .window_manager
            .set_maximized(other_ws_id, true)
            .unwrap();

        // A panel maps, changing `usable`.
        let panel_id = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(panel_id, top_panel_entry(30, true));
        state.arrange_layers();

        for id in [minimized_id, other_ws_id] {
            let geometry = state.window_manager.get(id).unwrap().geometry;
            assert_eq!(geometry, state.outputs[&0].usable);
            assert_eq!(geometry.height, 570);
        }
    }

    /// I3, second half: a surface anchored to all four edges with a `0x0`
    /// desired size -- the protocol's fill-the-output case, what lockers
    /// and fullscreen launchers use -- must get the whole usable box. The
    /// shipped rule fell through to the `else` arm and handed it a centered
    /// 200x200. The offset origin proves it used the real box rather than
    /// a `(0, 0)` fallback.
    #[test]
    fn a_four_edge_anchored_layer_surface_fills_the_usable_box() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 100,
                y: 50,
                width: 800,
                height: 600,
            },
        );
        let id = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(
            id,
            LayerEntry {
                output: 0,
                sequence: 0,
                layer: wlr::Layer::Overlay,
                anchor: wlr::Anchor {
                    top: true,
                    bottom: true,
                    left: true,
                    right: true,
                },
                exclusive: 0,
                size: (0, 0),
                interactive: true,
                mapped: true,
                last_configured: None,
                margin: (0, 0, 0, 0),
            },
        );
        state.configure_layer(id);
        assert_eq!(
            state.layers[&id].last_configured,
            Some((800, 600, 100, 50)),
            "all four anchors with a 0x0 desired size fills the box, not a centered 200x200"
        );
    }

    /// The other fill spelling the protocol allows: *no* anchors and a
    /// `0x0` desired size. Same answer, and the same arm of
    /// `layer_axis_placement` (neither edge, no desired -> span).
    #[test]
    fn an_unanchored_zero_sized_layer_surface_also_fills_the_usable_box() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let id = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(
            id,
            LayerEntry {
                output: 0,
                sequence: 0,
                layer: wlr::Layer::Overlay,
                anchor: wlr::Anchor {
                    top: false,
                    bottom: false,
                    left: false,
                    right: false,
                },
                exclusive: 0,
                size: (0, 0),
                interactive: true,
                mapped: true,
                last_configured: None,
                margin: (0, 0, 0, 0),
            },
        );
        state.configure_layer(id);
        assert_eq!(state.layers[&id].last_configured, Some((800, 600, 0, 0)));
    }

    /// And an unanchored surface that *did* name a size is still centered
    /// at exactly that size -- the one behavior of the old `else` arm that
    /// was already right, kept.
    #[test]
    fn an_unanchored_sized_layer_surface_is_centered() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let id = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(
            id,
            LayerEntry {
                output: 0,
                sequence: 0,
                layer: wlr::Layer::Overlay,
                anchor: wlr::Anchor {
                    top: false,
                    bottom: false,
                    left: false,
                    right: false,
                },
                exclusive: 0,
                size: (400, 200),
                interactive: true,
                mapped: true,
                last_configured: None,
                margin: (0, 0, 0, 0),
            },
        );
        state.configure_layer(id);
        assert_eq!(
            state.layers[&id].last_configured,
            Some((400, 200, 200, 200))
        );
    }

    /// Finding 7, security: a client-supplied `desired` size that dwarfs
    /// the output (up to `u32::MAX`) must not wrap negative on the `as
    /// i32` cast -- clamped to the output's own span first, `configure_layer`
    /// must never hand wlroots a negative width/height.
    #[test]
    fn a_pathologically_large_desired_size_is_clamped_to_the_output() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let id = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(
            id,
            LayerEntry {
                output: 0,
                sequence: 0,
                layer: wlr::Layer::Top,
                anchor: wlr::Anchor {
                    top: false,
                    bottom: false,
                    left: false,
                    right: false,
                },
                exclusive: 0,
                size: (u32::MAX, u32::MAX),
                interactive: true,
                mapped: true,
                last_configured: None,
                margin: (0, 0, 0, 0),
            },
        );
        state.configure_layer(id);
        let (w, h, _, _) = state.layers[&id].last_configured.unwrap();
        assert_eq!(
            w, 800,
            "width must clamp to the output's own span, not wrap negative"
        );
        assert_eq!(
            h, 600,
            "height must clamp to the output's own span, not wrap negative"
        );
    }

    /// `layer_axis_placement` directly, for the same clamp: `desired` past
    /// `span` is bounded to `span` before the cast, whichever of `start`/
    /// `end` is set.
    #[test]
    fn layer_axis_placement_clamps_desired_to_the_span() {
        assert_eq!(
            layer_axis_placement(false, false, u32::MAX, 0, 800),
            (800, 0)
        );
        assert_eq!(
            layer_axis_placement(true, false, u32::MAX, 0, 800),
            (800, 0),
            "flush start, still clamped"
        );
        assert_eq!(
            layer_axis_placement(false, true, u32::MAX, 0, 800),
            (800, 0),
            "flush end, still clamped"
        );
    }

    // --- Final review I1: a remapped layer surface must be reconfigured ---

    /// I1 at the model level (the wire-level half lives in
    /// `client_protocol::a_remapped_layer_panel_is_configured_again`):
    /// `layer_surface_unmapped` must forget `last_configured`, or
    /// `configure_layer`'s storm guard suppresses the mandatory configure
    /// the remap needs -- with an identical placement, which is the normal
    /// case for an auto-hide panel, the guard matches and the client hangs
    /// forever.
    #[test]
    fn unmapping_a_layer_surface_forgets_its_placement_so_a_remap_reconfigures() {
        use wlr::ToplevelHandler;

        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let id = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(id, top_panel_entry(30, true));

        state.configure_layer(id);
        assert_eq!(state.layers[&id].last_configured, Some((800, 30, 0, 0)));

        state.layer_surface_unmapped(id);
        assert_eq!(
            state.layers[&id].last_configured, None,
            "an unmap must forget the placement -- wlroots resets `initialized`, so the remap needs a fresh configure"
        );

        // The remap: same output, same anchors, so the recomputed placement
        // is byte-identical to the one before the unmap. That is precisely
        // the case the storm guard used to swallow.
        if let Some(entry) = state.layers.get_mut(&id) {
            entry.mapped = true;
        }
        state.configure_layer(id);
        assert_eq!(
            state.layers[&id].last_configured,
            Some((800, 30, 0, 0)),
            "the remap must re-send the identical placement, not be suppressed as unchanged"
        );
    }

    // --- Final review I2: unmapping on an inactive workspace ---

    /// I2. A window focused on workspace 2 unmaps while workspace 1 is
    /// active. Before the fix, `unmapped` re-picked only when the unmapping
    /// window was the *active* workspace's focus, so workspace 2 kept a
    /// `focused_window` pointer aimed at an unmapped row; switching back
    /// re-picked only on `is_none()`, so the pointer survived, the seat went
    /// dead (correctly refusing an invisible window), and `close`/
    /// `maximize`/`fullscreen`/`snap` all still resolved to it.
    #[test]
    fn unmapping_on_an_inactive_workspace_does_not_leave_a_stale_focus_pointer() {
        use wlr::ToplevelHandler;

        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );

        let key = crate::wayland::ToplevelKey::for_test(1);
        state.new_toplevel(key, "a", "A", 1);
        let id = state.wayland.window_for(key).expect("bound");

        // Focus it on workspace 1 (`move_to_workspace` switches there and
        // focuses it), then leave for workspace 0.
        state
            .move_to_workspace(id, 1)
            .expect("moved to workspace 1");
        assert_eq!(
            state.window_manager.focused_window().map(|w| w.id),
            Some(id)
        );
        state.switch_workspace(0).expect("switched away");

        // The unmap happens while workspace 1 is *not* the active one.
        state.unmapped(wlr::ToplevelId::dangling_nth_for_test(1));

        state.switch_workspace(1).expect("switched back");
        assert!(
            state.window_manager.focused_window().is_none(),
            "workspace 1 must have no focused window: its only candidate is unmapped"
        );
        assert!(
            state.window_manager.get(id).is_some_and(|w| !w.focused),
            "the unmapped row must not still claim focus"
        );
        // The consequence that made the stale pointer actionable rather
        // than merely untidy: a focus-targeted command must find nothing.
        assert!(
            state.apply_action("close").is_none(),
            "a close action must not resolve to the unmapped window"
        );
        assert!(
            state.apply_action("maximize").is_none(),
            "a maximize action must not resolve to the unmapped window"
        );
    }

    /// The other half of I2's fix: `switch_workspace`'s guard widened from
    /// `is_none()` to "no focusable focus", which also covers the
    /// pre-existing minimized case -- switching to a workspace whose focus
    /// pointer names a minimized window now hands focus to a real
    /// candidate instead of leaving the seat dead.
    #[test]
    fn switching_to_a_workspace_whose_focus_is_minimized_repicks() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );

        let a = state.window_manager.add_window(
            "a",
            "A",
            1,
            Rectangle {
                x: 0,
                y: 0,
                width: 100,
                height: 100,
            },
        );
        let b = state.window_manager.add_window(
            "b",
            "B",
            2,
            Rectangle {
                x: 0,
                y: 0,
                width: 100,
                height: 100,
            },
        );
        // `b` was added second so it is focused; minimize it and leave.
        assert_eq!(state.window_manager.focused_window().map(|w| w.id), Some(b));
        state.window_manager.set_minimized(b, true);
        state.switch_workspace(1).expect("switched away");
        state.switch_workspace(0).expect("switched back");

        assert_eq!(
            state.window_manager.focused_window().map(|w| w.id),
            Some(a),
            "a minimized focus pointer must be re-picked on switch-back, not kept"
        );
    }

    // -- T5: output-management (persisted display config) ----------------
    //
    // These cover the runtime-independent halves of Task 5: the persisted
    // config lookup/round-trip, the `AppliedHead` -> `DisplayConfig` upsert,
    // the transform integer mapping, and the offscreen-window reclaim a
    // shrinking apply triggers. The live-output halves -- `new_output`
    // committing mode/scale/transform/position on a real `wlr::Output`, and
    // `output_configuration_applied` re-deriving geometry through
    // `output_layout_box` -- need an attached `wlr::Runtime` (both handlers
    // early-return without one), so they are exercised end-to-end by the
    // protocol round-trip in T6/T7 rather than here. See the task notes.

    fn head(name: &str, enabled: bool) -> wlr::AppliedHead {
        wlr::AppliedHead {
            name: Some(name.to_string()),
            enabled,
            width: 1920,
            height: 1080,
            refresh_mhz: 60_000,
            x: 0,
            y: 0,
            scale: 1.0,
            transform: wlr::Transform::Normal,
        }
    }

    #[test]
    fn transform_integer_mapping_round_trips_every_variant() {
        for value in 0..=7 {
            let t = State::transform_from_i32(value);
            assert_eq!(
                State::transform_to_i32(t),
                value,
                "transform {value} must round-trip"
            );
        }
        // Out-of-range falls back to Normal (0), not a panic.
        assert_eq!(State::transform_from_i32(99), wlr::Transform::Normal);
    }

    #[test]
    fn upsert_displays_inserts_new_and_replaces_by_name() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        assert!(state.config.displays.is_empty());

        // Two distinct outputs -> two appended entries.
        state.upsert_displays_from_heads(&[head("DP-1", true), head("HDMI-A-1", true)]);
        assert_eq!(state.config.displays.len(), 2);
        assert_eq!(state.config.displays[0].name, "DP-1");
        assert_eq!(state.config.displays[1].name, "HDMI-A-1");

        // DP-1 is disabled: what it had stays, for when it is enabled again.
        let before = state.config.displays[0].clone();
        let mut disabled = head("DP-1", false);
        (disabled.width, disabled.height, disabled.scale) = (0, 0, 1.0);
        state.upsert_displays_from_heads(&[disabled]);
        assert_eq!(state.config.displays.len(), 2, "no duplicate");
        let expected = icedtea_registry_schema::DisplayConfig {
            enabled: false,
            ..before
        };
        assert_eq!(state.config.displays[0], expected);
        // And enabled with something else: that replaces it, in place.
        let mut enabled = head("DP-1", true);
        (enabled.width, enabled.height, enabled.scale) = (2560, 1440, 2.0);
        enabled.transform = wlr::Transform::R270;
        state.upsert_displays_from_heads(&[enabled]);
        assert_eq!(state.config.displays.len(), 2);
        let dp1 = &state.config.displays[0];
        assert_eq!((dp1.enabled, dp1.width, dp1.height), (true, 2560, 1440));
        assert_eq!((dp1.scale, dp1.transform), (2.0, 3));
    }

    #[test]
    fn what_was_changed_before_the_saved_displays_were_known_is_kept() {
        let display = |name: &str, enabled, width, scale| icedtea_registry_schema::DisplayConfig {
            name: name.to_string(),
            enabled,
            width,
            height: width,
            refresh_mhz: 60_000,
            place: Some((7, 7)),
            scale,
            transform: 0,
        };
        let mut saved = vec![
            display("DP-1", true, 100, 2.0),
            display("DP-2", true, 100, 2.0),
            display("DP-3", true, 100, 2.0),
        ];
        State::keep_changed_displays(
            &mut saved,
            &[
                display("DP-1", true, 200, 3.0),
                display("DP-2", false, 0, 1.0),
                display("DP-4", true, 200, 1.0),
            ],
        );
        assert_eq!(
            saved,
            [
                display("DP-1", true, 200, 3.0),
                // With what it is to have once it is enabled again.
                display("DP-2", false, 100, 2.0),
                display("DP-3", true, 100, 2.0),
                display("DP-4", true, 200, 1.0),
            ]
        );
    }

    #[test]
    fn changes_of_displays_are_saved_in_order_and_until_they_are() {
        use icedtea_registry_schema::DisplayConfig;
        let display = |name: &str, x| {
            let mut state = State::new(default_config(), crossbeam_channel::unbounded().0);
            state.upsert_displays_from_heads(&[head(name, true)]);
            let mut display = state.config.displays.remove(0);
            display.place = Some((x, 0));
            display
        };
        let (changed, changes) = crossbeam_channel::unbounded();
        for (name, x) in [("DP-1", 1), ("DP-2", 1), ("DP-1", 2)] {
            changed.send(vec![display(name, x)]).unwrap();
        }
        let (tried, tries) = crossbeam_channel::unbounded();
        let mut left_to_fail = 4;
        let worker = std::thread::spawn(move || {
            let save = |displays: &[DisplayConfig]| {
                let shown = displays
                    .iter()
                    .map(|d| (d.name.clone(), d.place.expect("placed").0));
                tried.send(shown.collect::<Vec<_>>()).unwrap();
                if left_to_fail > 0 {
                    left_to_fail -= 1;
                    return Err(icedtea_registry::RegistryError::Unavailable("gone".into()));
                }
                // It cannot be read there, and is left alone.
                Ok(vec![displays::output_root("DP-2")])
            };
            let stored = StoredDisplays::default();
            save_displays(&changes, save, std::time::Duration::from_millis(1), &stored);
            stored
        });
        let next = || {
            let tried = tries.recv_timeout(std::time::Duration::from_secs(5));
            tried.expect("it is tried again")
        };
        let both = |x| vec![("DP-1".to_string(), x), ("DP-2".to_string(), 1)];
        let tried: Vec<_> = (0..5).map(|_| next()).collect();
        let first = both(1)[..1].to_vec();
        assert_eq!(tried, [first, both(1), both(2), both(2), both(2)]);
        // It has worked, and what is saved is done with.
        changed.send(vec![display("DP-3", 3)]).unwrap();
        assert_eq!(next(), [("DP-3".to_string(), 3)]);
        drop(changed);
        let stored = worker.join().expect("it ends with the compositor");
        let expected = HashMap::from([("DP-1".to_string(), 3), ("DP-3".to_string(), 4)]);
        assert_eq!(*stored.lock().unwrap(), expected);
    }

    /// Another output is as this compositor last knew it, not as it is stored.
    // Mutation check: save all of `config.displays`.
    #[test]
    fn a_save_leaves_the_displays_that_were_not_changed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = direct_registry(&dir.path().join("registry.redb"));
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.registry = Some(registry.clone());
        state.upsert_displays_from_heads(&[head("DP-1", true), head("DP-2", true)]);
        state.spawn_config_save(&["DP-1"]);
        let stored = || icedtea_registry_schema::DisplayConfig::load_all(&registry).expect("load");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while stored().is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(stored(), state.config.displays[..1]);
    }

    /// What becomes of an Apply over two outputs, whatever it says of them, is stored of them,
    /// and was last known of that: what it changes is stored, or all if it changes nothing.
    /// From then on that is what a reload leaves and a hotplug brings, also if it could not be
    /// stored. Before the saved displays were read it is only what it changes.
    // Mutation checks: store all, or what is new against `config.displays`; store nothing if
    // nothing is new; take what was left alone for stored; store all before they were read.
    #[test]
    fn an_apply_stores_what_it_changes_or_else_everything() {
        for number in 0..3 * 3 * 4 * 3 {
            with_headless_outputs(
                2,
                |_| {},
                move |state, runtime| an_apply_is_stored(state, runtime, number),
            );
        }
    }

    fn an_apply_is_stored(state: &mut State, runtime: &wlr::Runtime, number: usize) {
        use wlr::OutputHandler as _;
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Says {
            Same,
            Scale,
            Off,
        }
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Stored {
            Same,
            Other,
            Nothing,
            Damage,
        }
        const SAYS: [Says; 3] = [Says::Same, Says::Scale, Says::Off];
        const STORED: [Stored; 4] = [Stored::Same, Stored::Other, Stored::Nothing, Stored::Damage];
        let says = [SAYS[number % 3], SAYS[number / 3 % 3]];
        let before = STORED[number / 9 % 4];
        let is_known = number / 36 == 1;
        let is_loaded = number / 36 < 2;
        let case = format!("{says:?} over {before:?}, known: {is_known}, loaded: {is_loaded}");

        let mut outputs: Vec<_> = state
            .output_ids
            .iter()
            .map(|(id, index)| (state.outputs[index].name.clone(), *id))
            .collect();
        outputs.sort_by(|a, b| a.0.cmp(&b.0));
        let live: Vec<_> = outputs
            .iter()
            .map(|(name, id)| {
                let (x, y, width, height) = runtime.output_layout_box(*id).expect("it is on");
                wlr::AppliedHead {
                    width,
                    height,
                    x,
                    y,
                    ..head(name, true)
                }
            })
            .collect();
        state.upsert_displays_from_heads(&live);
        let is_now = std::mem::take(&mut state.config.displays);
        let mut other = is_now.clone();
        for display in &mut other {
            display.scale = 3.0;
        }

        let store = icedtea_registry::Store::in_memory(icedtea_registry_schema::schema()).unwrap();
        let is_stored = match before {
            Stored::Same => Some(&is_now),
            Stored::Other => Some(&other),
            Stored::Nothing | Stored::Damage => None,
        };
        if before == Stored::Damage {
            for display in &is_now {
                let path = displays::output_root(&display.name);
                store.set_raw(&path, &[250, 1]).unwrap();
            }
        }
        let registry = Registry::direct(std::sync::Arc::new(std::sync::Mutex::new(store)));
        let is_stored = is_stored.cloned().unwrap_or_default();
        displays::DisplayConfig::save_all(&registry, &is_stored).unwrap();
        state.registry = Some(registry.clone());
        state.displays_loaded = is_loaded;
        // What was known is right, or somebody else has stored something since.
        state.config.displays = match (is_known, before) {
            (true, _) => is_stored.clone(),
            (false, Stored::Other) => is_now.clone(),
            (false, _) => other.clone(),
        };
        let mut known = state.config.displays.clone();
        if !is_loaded {
            state.config.displays.clear();
            known = is_stored.clone();
        }

        let mut heads = live.clone();
        for ((applied, says), (name, id)) in heads.iter_mut().zip(says).zip(&outputs) {
            match says {
                Says::Same => {}
                Says::Scale => applied.scale = 2.0,
                Says::Off => {
                    let output = runtime.output(*id).expect("it is there");
                    output.disable().expect("off");
                    let (width, height) = (0, 0);
                    *applied = wlr::AppliedHead {
                        width,
                        height,
                        ..head(name, false)
                    };
                }
            }
        }
        state.output_configuration_applied(heads);

        let find = |of: &[displays::DisplayConfig], name: &str| {
            of.iter().find(|display| display.name == name).cloned()
        };
        let is_kept = says == [Says::Same; 2] && is_loaded;
        let mut in_store = Vec::new();
        let mut in_use = Vec::new();
        for (at, now) in is_now.iter().enumerate() {
            let stored = find(&is_stored, &now.name);
            let mut wanted = match says[at] {
                Says::Same => is_kept.then(|| now.clone()),
                Says::Scale => Some(displays::DisplayConfig {
                    scale: 2.0,
                    ..now.clone()
                }),
                // The last one stays on, and nothing is stored of that.
                Says::Off if says[0] == Says::Off && at == 1 => None,
                Says::Off => {
                    let had = find(&known, &now.name);
                    let mut had = had.unwrap_or_else(|| displays::DisplayConfig {
                        width: 0,
                        height: 0,
                        ..now.clone()
                    });
                    had.enabled = false;
                    if had.width == 0 {
                        (had.width, had.height, had.refresh_mhz) = (now.width, now.height, 0);
                    }
                    Some(had)
                }
            };
            // How they are to each other can only be stored of all: it is of any others too.
            let is_known = find(&known, &now.name).is_some();
            if wanted.is_none() && !is_known && says != [Says::Same; 2] {
                wanted = Some(match says[at] {
                    // In its preferred mode. A headless one has none.
                    is if is == Says::Off || !is_loaded => displays::DisplayConfig {
                        refresh_mhz: 0,
                        ..now.clone()
                    },
                    _ => now.clone(),
                });
            }
            in_use.extend(wanted.clone().or(stored.clone()));
            in_store.extend(match before {
                Stored::Damage => None,
                _ => wanted.or(stored),
            });
        }
        let saves = state.display_saves.0;
        assert_eq!(saves, u64::from(is_loaded), "{case}: something is stored");
        if !is_loaded {
            state.reload_config_from_disk();
        }
        // Then they are at places with other sizes. That is for the test of the arrangement.
        let of = |displays: &[displays::DisplayConfig]| {
            let mut displays = displays.to_vec();
            for display in displays.iter_mut().filter(|_| !is_loaded) {
                display.place = None;
            }
            displays
        };
        let start = std::time::Instant::now();
        let load = || displays::DisplayConfig::load_all(&registry).unwrap();
        while of(&load()) != of(&in_store) {
            let stored = displays::DisplayConfig::load_all(&registry);
            assert!(
                start.elapsed().as_secs() < 10,
                "{case}: {stored:?}, not {in_store:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        // The second one certainly begins after it is known what became of the save.
        for _ in 0..2 {
            state.reload_config_from_disk();
            state.config.displays.sort_by(|a, b| a.name.cmp(&b.name));
            assert_eq!(
                of(&state.config.displays),
                of(&in_use),
                "{case}: after a reload"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // As when it is plugged in again.
        for (name, id) in &outputs {
            let output = runtime.output(*id).expect("it is there");
            let scale = state.light_output(&output, name).expect("it is lit");
            let wanted = find(&in_use, name).map_or(1.0, |display| display.scale);
            assert_eq!(scale, wanted, "{case}: after a hotplug");
        }
    }

    /// Whatever clients ask for, and whatever goes, comes, or is read from the settings, in any
    /// order: the outputs start at 0,0, none is over another, and the pointer gets to each. They
    /// are to each other as a client had asked last, whatever was off since, and so they are
    /// after a login, once anything is stored. Their windows and wallpapers are where they are.
    // Mutation checks: have the wallpaper not follow; take what is told of one that is off for
    // the place it is to have; store only what is new; have what is off, or unplugged, or resized
    // change the arrangement; let a shift of all be one; have clients told in the middle of a
    // request; keep nothing but what was saved from somebody else; take 0,0 of one that is off for
    // a place, or no place that is saved for 0,0; keep each request until they are read.
    #[test]
    fn outputs_in_a_row_start_at_the_origin_and_keep_their_arrangement() {
        the_outputs_keep_their_arrangement(Start::Row);
    }

    /// The same if they are saved, with two others that are saved to be at one place.
    #[test]
    fn saved_outputs_start_at_the_origin_and_keep_their_arrangement() {
        the_outputs_keep_their_arrangement(Start::Saved);
    }

    /// The same if clients ask for something before that is read.
    // Mutation check: do not apply that to what is read.
    #[test]
    fn outputs_that_are_read_late_start_at_the_origin_and_keep_their_arrangement() {
        the_outputs_keep_their_arrangement(Start::Late);
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Start {
        Row,
        Saved,
        Late,
    }

    fn the_outputs_keep_their_arrangement(start: Start) {
        const COUNT: usize = 26;
        for number in 0..COUNT.pow(3) {
            let steps = [0, 1, 2].map(|i| number / COUNT.pow(i) % COUNT);
            // The last kind is that they are read.
            let reads = steps.iter().filter(|step| **step == COUNT - 1).count();
            if reads > usize::from(start == Start::Late) {
                continue;
            }
            // Each start of the backend counts on in the same process.
            static STARTED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let number = STARTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let names = [1, 2, 3].map(|i| format!("HEADLESS-{}", 3 * number + i));
            // Above, on the left, and in the middle. The others were once on the left above.
            let places = [(0, -720), (-1280, 0), (0, 0), (-1280, -720), (-1280, -720)];
            let gone = ["X".to_string(), "Y".to_string()];
            let saved: Vec<_> = names
                .iter()
                .chain(&gone)
                .zip(places)
                .map(|(name, (x, y))| icedtea_registry_schema::DisplayConfig {
                    name: name.clone(),
                    enabled: true,
                    width: 1280,
                    height: 720,
                    refresh_mhz: 0,
                    place: Some((x, y)),
                    scale: 1.0,
                    transform: 0,
                })
                .collect();
            let known = saved.clone();
            let before = move |state: &mut State| {
                state.displays_loaded = start != Start::Late;
                if start == Start::Saved {
                    state.config.displays = known;
                }
            };
            with_headless_outputs(3, before, move |state, runtime| {
                outputs_keep_their_arrangement(state, runtime, &names, steps, start, &saved);
            });
        }
    }

    /// The outputs that nobody has placed go along when one before them gets another size, and
    /// their windows with them.
    ///
    /// Mutation checks: do not have `should_stop` follow them; have `output_committed` not tell.
    #[test]
    fn windows_go_along_in_a_row_of_outputs_that_gets_shorter() {
        use wlr::{LoopHandler as _, OutputHandler as _};
        with_headless_outputs(
            2,
            |_| {},
            |state, runtime| {
                let at = |state: &State, x: i32| {
                    let is_it = |(id, index): (&wlr::OutputId, &u32)| {
                        (state.outputs[index].geometry.x == x).then_some((*id, *index))
                    };
                    state
                        .output_ids
                        .iter()
                        .find_map(is_it)
                        .expect("one is there")
                };
                let ((first, _), (_, second)) = (at(state, 0), at(state, 1280));
                let geometry = Rectangle {
                    x: 1380,
                    y: 100,
                    width: 300,
                    height: 200,
                };
                let window = state.window_manager.add_window("a", "A", 1, geometry);
                state.arrange_layers();
                let output = runtime.output(first).expect("there");
                output.set_mode(800, 600, 0).expect("smaller");
                state.output_committed(
                    &output,
                    wlr::CommittedFields::MODE,
                    std::time::Duration::ZERO,
                );
                state.should_stop();
                assert_eq!(state.outputs[&second].geometry.x, 800);
                let is = state.window_manager.get(window).expect("there").geometry;
                assert_eq!(is, Rectangle { x: 900, ..geometry });
            },
        );
    }

    /// What a client asked for before the saved displays were read holds once they are, whichever
    /// of the outputs that is about. How they are then is stored: where they are, and how large
    /// without their scale, also of those that were saved without a mode.
    // Mutation checks: do not settle if all were changed; store the size in the layout, or where
    // they would be with the sizes that were saved.
    #[test]
    fn how_the_outputs_are_after_a_late_read_is_stored() {
        use wlr::{LoopHandler as _, OutputHandler as _};
        for scaled in [vec![0], vec![1], vec![0, 1]] {
            let before = |state: &mut State| state.displays_loaded = false;
            with_headless_outputs(3, before, move |state, runtime| {
                let mut ids: Vec<(String, wlr::OutputId)> = state
                    .output_ids
                    .iter()
                    .map(|(id, index)| (state.outputs[index].name.clone(), *id))
                    .collect();
                ids.sort_by_key(|(_, id)| runtime.output_layout_box(*id));
                let scale = |state: &mut State, id: wlr::OutputId| {
                    let output = runtime.output(id).expect("there");
                    output.set_scale(2.0).expect("scaled");
                    let fields = wlr::CommittedFields::SCALE;
                    state.output_committed(&output, fields, std::time::Duration::ZERO);
                };
                let told: Vec<_> = ids[..2]
                    .iter()
                    .map(|(_, id)| runtime.output_layout_box(*id).expect("on"))
                    .collect();
                for i in &scaled {
                    scale(state, ids[*i].1);
                }
                let heads = scaled.iter().map(|i| wlr::AppliedHead {
                    x: told[*i].0,
                    y: told[*i].1,
                    width: 1280,
                    height: 720,
                    scale: 2.0,
                    ..head(&ids[*i].0, true)
                });
                state.output_configuration_applied(heads.collect());
                // The last one is not saved, and is not in that request.
                scale(state, ids[2].1);
                let index = state.output_ids[&ids[2].1];
                state.outputs.get_mut(&index).expect("on").scale = 2.0;
                state.should_stop();

                // The other way round.
                let mut config = state.config.clone();
                config.displays = [(0, 5000), (1, 0)]
                    .map(
                        |(i, x): (usize, i32)| icedtea_registry_schema::DisplayConfig {
                            name: ids[i].0.clone(),
                            enabled: true,
                            width: 0,
                            height: 0,
                            refresh_mhz: 0,
                            place: Some((x, 0)),
                            // It cannot be that, and so is not as large as that says.
                            scale: 100.0,
                            transform: 0,
                        },
                    )
                    .to_vec();
                state.apply_reloaded_config(config);
                state.should_stop();
                let is = |i: usize| runtime.output_layout_box(ids[i].1).expect("on");
                assert_eq!(is(1).0, 0, "{scaled:?}");
                assert_eq!(is(0).0, is(1).2, "{scaled:?}");
                assert_eq!(is(2).0, is(1).2 + is(0).2, "{scaled:?}");
                for (i, (name, _)) in ids.iter().enumerate() {
                    let mut displays = state.config.displays.iter();
                    let stored = displays.find(|saved| saved.name == *name).expect("stored");
                    assert_eq!(stored.place, Some((is(i).0, is(i).1)), "{scaled:?}: {i}");
                    let size = (stored.width, stored.height);
                    assert_eq!(size, (1280, 720), "{scaled:?}: {i}");
                }
            });
        }
    }

    /// Somebody who saves only a scale has not taken the place from what is saved.
    // Mutation check: do not save it again.
    #[test]
    fn a_place_that_somebody_else_has_left_out_is_saved_again() {
        let store = icedtea_registry::Store::in_memory(icedtea_registry_schema::schema()).unwrap();
        let registry = Registry::direct(std::sync::Arc::new(std::sync::Mutex::new(store)));
        let mut state = State::new(default_config(), crossbeam_channel::unbounded().0);
        state.registry = Some(registry.clone());
        state.upsert_displays_from_heads(&[wlr::AppliedHead {
            x: 1280,
            ..head("DP-1", true)
        }]);
        let mut wanted = state.config.displays.clone();
        (wanted[0].scale, wanted[0].place) = (1.5, None);
        displays::DisplayConfig::save_all(&registry, &wanted).unwrap();
        state.reload_config_from_disk();
        wanted[0].place = Some((1280, 0));
        assert_eq!(state.config.displays, wanted);
        let start = std::time::Instant::now();
        while displays::DisplayConfig::load_all(&registry).unwrap() != wanted {
            assert!(start.elapsed().as_secs() < 10, "it is not saved");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// One that is saved without a place comes beside those that have one.
    // Mutation check: take that for 0,0.
    #[test]
    fn a_saved_output_without_a_place_comes_after_the_others() {
        for bare in [0, 1] {
            let before = |state: &mut State| state.displays_loaded = false;
            with_headless_outputs(2, before, move |state, runtime| {
                let mut ids: Vec<(String, wlr::OutputId)> = state
                    .output_ids
                    .iter()
                    .map(|(id, index)| (state.outputs[index].name.clone(), *id))
                    .collect();
                ids.sort_by(|a, b| a.0.cmp(&b.0));
                let mut config = state.config.clone();
                let saved = |i: usize| icedtea_registry_schema::DisplayConfig {
                    name: ids[i].0.clone(),
                    enabled: true,
                    width: 1280,
                    height: 720,
                    refresh_mhz: 0,
                    place: (i != bare).then_some((0, 0)),
                    scale: 1.0,
                    transform: 0,
                };
                config.displays = vec![saved(0), saved(1)];
                state.apply_reloaded_config(config);
                let is = |i: usize| runtime.output_layout_box(ids[i].1).expect("on");
                assert_eq!((is(1 - bare).0, is(bare).0), (0, 1280), "{bare}");
            });
        }
    }

    /// One that is disabled is not in the layout. It is again if it has to stand in for the
    /// last other one, which is gone.
    // Mutation check: do not have `adopt_output` place it.
    #[test]
    fn a_disabled_output_that_stands_in_is_in_the_layout_again() {
        use wlr::{LoopHandler as _, OutputHandler as _};
        with_headless_outputs(
            2,
            |state| state.displays_loaded = true,
            |state, runtime| {
                let ids: Vec<(wlr::OutputId, u32)> =
                    state.output_ids.iter().map(|(id, i)| (*id, *i)).collect();
                let [(gone, _), (disabled, index)] = ids[..] else {
                    panic!("two: {ids:?}");
                };
                let name = state.outputs[&index].name.clone();
                let output = runtime.output(disabled).expect("there");
                output.disable().expect("off");
                state.output_configuration_applied(vec![wlr::AppliedHead {
                    width: 0,
                    height: 0,
                    ..head(&name, false)
                }]);
                state.should_stop();
                assert_eq!(runtime.output_layout_box(disabled), None);

                runtime.output(gone).expect("there").disable().expect("off");
                state.destroyed(gone);
                state.should_stop();
                let is = runtime.output_layout_box(disabled);
                assert_eq!(is, Some((0, 0, 1280, 720)), "it is on");
                let index = state.output_ids[&disabled];
                let known = state.outputs[&index].geometry;
                assert_eq!((known.width, known.height), (1280, 720));
            },
        );
    }

    /// Clients are told the same place of one that is disabled as long as nothing changes. One
    /// that repeats it, and moves another, would else have both at the same place.
    // Mutation checks: do not know its size once it is not in the layout; go by the size that it
    // was placed with, not by the one that it had.
    #[test]
    fn a_disabled_output_stays_where_it_is_told_to_be() {
        use wlr::OutputHandler as _;
        for (which, scale) in [(0, 1.0f32), (1, 1.0), (0, 2.0), (1, 2.0)] {
            with_headless_outputs(
                2,
                |state| state.displays_loaded = true,
                move |state, runtime| {
                    let ids = state.output_ids.iter();
                    let mut all: Vec<(i32, wlr::OutputId, String)> = ids
                        .map(|(id, index)| {
                            let output = &state.outputs[index];
                            (output.geometry.x, *id, output.name.clone())
                        })
                        .collect();
                    all.sort_by_key(|(x, ..)| *x);
                    let (_, disabled, name) = all.remove(which);
                    let (_, _, other) = all.remove(0);
                    let applied = |state: &State, name: &str, scale: f32| {
                        let mut on = state.outputs.values();
                        let on = on.find(|output| output.name == name).expect("on");
                        wlr::AppliedHead {
                            x: on.told.x,
                            y: on.told.y,
                            width: 1280,
                            height: 720,
                            scale,
                            ..head(name, true)
                        }
                    };
                    let output = runtime.output(disabled).expect("there");
                    output.set_scale(scale).expect("scaled");
                    let heads = vec![applied(state, &name, scale), applied(state, &other, 1.0)];
                    state.output_configuration_applied(heads);
                    output.disable().expect("off");
                    let long = (1280.0 / scale) as i32;
                    let expected = [(-long, 0), (1280, 0)][which];
                    for time in 0..3 {
                        let off = wlr::AppliedHead {
                            width: 0,
                            height: 0,
                            ..head(&name, false)
                        };
                        let heads = vec![off, applied(state, &other, 1.0)];
                        state.output_configuration_applied(heads);
                        let told = state.off_outputs[&disabled].told;
                        assert_eq!(told, expected, "{which}, {scale}: {time}");
                        assert_eq!(runtime.output_layout_box(disabled), None);
                    }
                },
            );
        }
    }

    fn outputs_keep_their_arrangement(
        state: &mut State,
        runtime: &wlr::Runtime,
        names: &[String; 3],
        steps: [usize; 3],
        start_as: Start,
        saved_displays: &[icedtea_registry_schema::DisplayConfig],
    ) {
        use wlr::OutputHandler as _;
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Does {
            /// A client has the last one above the first, or left of it.
            Above,
            Left,
            /// It has all of them elsewhere, or where they are.
            Shift,
            Same,
            /// The same as the last time, whatever it was told since.
            Again,
            /// It gives the first one another size and says nothing of the places.
            Scale,
            /// It switches this one, on the left of all others or on their right.
            Switch(usize, bool),
            /// It switches this one on, and says nothing of a place.
            On(usize),
            Power(usize),
            Reload,
            Unplug(usize),
            /// It has all in a row, the last one first, and switches on those that are off.
            Row,
            /// It switches this one on, and gives the one on the left another size.
            OnScaled(usize),
            /// Somebody else writes that the last one is on the left of all.
            Outside,
            /// The same, of a client that knows no place of what is off.
            Blind(usize),
            /// Somebody else saves only a scale of the last one.
            Bare,
            /// It gives each another size, one after the other, and then the one it had.
            Sizes,
            /// What was saved is read only now.
            Read,
        }
        const DOES: [Does; 26] = [
            Does::Above,
            Does::Left,
            Does::Shift,
            Does::Same,
            Does::Again,
            Does::Scale,
            Does::Switch(0, true),
            Does::Switch(1, true),
            Does::Switch(1, false),
            Does::Switch(2, false),
            Does::On(1),
            Does::On(2),
            Does::Power(0),
            Does::Power(1),
            Does::Power(2),
            Does::Reload,
            Does::Unplug(1),
            Does::Unplug(2),
            Does::Row,
            Does::OnScaled(1),
            Does::Outside,
            Does::Blind(1),
            Does::Blind(2),
            Does::Bare,
            Does::Sizes,
            Does::Read,
        ];
        type Place = (i32, i32);
        let mut ids: Vec<Option<wlr::OutputId>> = Vec::new();
        for name in names {
            let mut all = state.output_ids.iter();
            let id = all.find(|(_, index)| state.outputs[index].name == *name);
            ids.push(id.map(|(id, _)| *id));
        }
        // One that is off keeps its box there.
        let is_on = |state: &State, id: Option<wlr::OutputId>| {
            id.filter(|id| state.output_ids.contains_key(id))
        };
        let boxes = |state: &State, ids: &[Option<wlr::OutputId>]| -> Vec<Option<Rectangle>> {
            let of = |id: &Option<wlr::OutputId>| {
                let (x, y, width, height) = runtime.output_layout_box(is_on(state, *id)?)?;
                Some(Rectangle {
                    x,
                    y,
                    width,
                    height,
                })
            };
            ids.iter().map(of).collect()
        };
        let beside = |a: &Rectangle, b: &Rectangle| {
            let across = a.x.max(b.x) - (a.x + a.width).min(b.x + b.width);
            let down = a.y.max(b.y) - (a.y + a.height).min(b.y + b.height);
            (across, down)
        };
        let is_whole = |on: &[Rectangle]| {
            let pairs = || {
                on.iter()
                    .enumerate()
                    .flat_map(|(i, a)| on[..i].iter().map(move |b| (a, b)))
            };
            let is_over = |(a, b)| beside(a, b).0 < 0 && beside(a, b).1 < 0;
            let is_next = |(a, b)| matches!(beside(a, b), (0, ..0) | (..0, 0));
            !pairs().any(is_over) && pairs().filter(|pair| is_next(*pair)).count() + 1 >= on.len()
        };
        let from_origin = |all: &[Option<Rectangle>]| -> Vec<Option<Rectangle>> {
            let left = all
                .iter()
                .flatten()
                .map(|is| is.x)
                .min()
                .unwrap_or_default();
            let top = all
                .iter()
                .flatten()
                .map(|is| is.y)
                .min()
                .unwrap_or_default();
            let to = |is: Rectangle| Rectangle {
                x: is.x - left,
                y: is.y - top,
                ..is
            };
            all.iter().map(|is| is.map(to)).collect()
        };
        let start: Vec<Option<Place>> = boxes(state, &ids)
            .iter()
            .map(|is| is.map(|is| (is.x, is.y)))
            .collect();
        if start_as == Start::Saved {
            let saved = [(1280, 0), (0, 720), (1280, 720)];
            assert_eq!(start, saved.map(Some), "as saved");
        } else {
            // In the order in which they came, whichever that is.
            let mut row = start.clone();
            row.sort_unstable();
            assert_eq!(row, [(0, 0), (1280, 0), (2560, 0)].map(Some), "in a row");
        }
        let image = image::RgbaImage::from_pixel(2, 2, image::Rgba([9, 9, 9, 255]));
        state.wallpaper.set_decoded(Some(image));
        state.sync_wallpaper_nodes();
        // On each a window.
        let mut windows = Vec::new();
        for (i, at) in start.iter().enumerate() {
            let (x, y) = at.expect("on");
            let geometry = Rectangle {
                x: x + 100,
                y: y + 100,
                width: 300,
                height: 200,
            };
            windows.push((i, state.window_manager.add_window("a", "A", 1, geometry)));
        }
        state.arrange_layers();
        let mut asked: Option<Vec<Option<Place>>> = None;
        // Whether the last thing was that a client has moved some.
        let mut has_wished = false;
        // Whether it was a request that is kept until the saved ones are read.
        let mut has_asked = false;
        // Those that were on when that was last saved.
        let mut on_as_stored = start.clone();
        // Whether they have the sizes that they were placed with.
        let mut is_as_placed = true;
        // How they were when these were on, since that was last changed.
        let mut known: Vec<Vec<Option<Rectangle>>> = vec![boxes(state, &ids)];

        for (step, number) in steps.iter().enumerate() {
            let does = DOES[*number];
            let case = format!(
                "{start_as:?}, {:?}",
                steps[..=step].iter().map(|i| DOES[*i]).collect::<Vec<_>>()
            );
            let was = boxes(state, &ids);
            let is: Vec<Option<Place>> = was.iter().map(|is| is.map(|is| (is.x, is.y))).collect();
            let on: Vec<usize> = (0..3).filter(|i| is[*i].is_some()).collect();
            let told = ids.iter().zip(&is).map(|(id, is)| {
                let off = id.and_then(|id| state.off_outputs.get(&id));
                is.or(off.map(|off| off.told))
            });
            let told: Vec<Option<Place>> = told.collect();
            let (first, last) = (on[0], on[on.len() - 1]);
            let at = |i: usize| was[i].expect("it is on");
            let mut scale = None;
            // What a client asks for.
            let mut asks: Option<Vec<Option<Place>>> = None;
            match does {
                Does::Above | Does::Left => {
                    if first == last {
                        return;
                    }
                    let mut all = is.clone();
                    all[last] = Some(match does {
                        Does::Above => (at(first).x, at(first).y - at(last).height),
                        _ => (at(first).x - at(last).width, at(first).y),
                    });
                    asks = Some(all);
                }
                Does::Shift => {
                    let to = |at: &Option<Place>| at.map(|(x, y)| (x - 300, y + 200));
                    asks = Some(is.iter().map(to).collect());
                }
                Does::Same => asks = Some(is.clone()),
                Does::Again => {
                    let on = |all: &Vec<Option<Place>>| {
                        all.iter().map(Option::is_some).collect::<Vec<_>>()
                    };
                    asks = asked.take().filter(|asked| on(asked) == on(&is));
                    if asks.is_none() {
                        return;
                    }
                }
                Does::Scale => {
                    scale = Some(first);
                    asks = Some(is.clone());
                }
                Does::Switch(i, is_left) => {
                    let mut all = is.clone();
                    if ids[i].is_none() || on == [i] {
                        return;
                    }
                    let row = on.iter().map(|i| at(*i));
                    all[i] = match is[i] {
                        Some(_) => None,
                        None if is_left => row.min_by_key(|is| is.x).map(|is| (is.x - 1280, is.y)),
                        None => row
                            .max_by_key(|is| is.x + is.width)
                            .map(|is| (is.x + is.width, is.y)),
                    };
                    asks = Some(all);
                }
                Does::On(i) | Does::OnScaled(i) | Does::Blind(i) => {
                    // `wlr` fills in what it knows of it.
                    let Some(id) = ids[i].filter(|_| is[i].is_none()) else {
                        return;
                    };
                    let mut all = is.clone();
                    all[i] = Some(match does {
                        Does::Blind(_) => (0, 0),
                        _ => state.off_outputs[&id].told,
                    });
                    if matches!(does, Does::OnScaled(_)) {
                        scale = on.iter().copied().min_by_key(|i| at(*i).x);
                    }
                    asks = Some(all);
                }
                Does::Power(i) => {
                    let (Some(id), false) = (ids[i], on == [i]) else {
                        return;
                    };
                    let is_disabled = state.off_outputs.get(&id);
                    if is_disabled.is_some_and(|off| off.why == OffReason::Disabled) {
                        return;
                    }
                    let mode = match is[i] {
                        Some(_) => wlr::PowerMode::Off,
                        None => wlr::PowerMode::On,
                    };
                    state.output_power_mode_requested(id, mode);
                }
                Does::Row => {
                    let mut left = 0;
                    let mut all = is.clone();
                    for i in [2, 1, 0] {
                        if let Some(output) = ids[i].and_then(|id| runtime.output(id)) {
                            all[i] = Some((left, 0));
                            left += output.effective_resolution().0;
                        }
                    }
                    asks = Some(all);
                }
                Does::Outside => {
                    let mut config = state.config.clone();
                    let places = config.displays.iter().filter_map(|saved| saved.place);
                    let left = places.map(|(x, _)| x).min();
                    let mut displays = config.displays.iter_mut();
                    let saved = displays.find(|saved| saved.name == names[last]);
                    let (Some(saved), Some(left), true) = (saved, left, state.displays_loaded)
                    else {
                        return;
                    };
                    let (_, y) = saved.place.unwrap_or_default();
                    saved.place = Some((left - 1280, y));
                    state.apply_reloaded_config(config);
                }
                Does::Bare => {
                    if !state.displays_loaded || at(last).width != 1280 {
                        return;
                    }
                    let mut config = state.config.clone();
                    let mut displays = config.displays.iter();
                    let known = displays.find(|saved| saved.name == names[last]);
                    let place = known.and_then(|known| known.place);
                    config.displays.retain(|saved| saved.name != names[last]);
                    config
                        .displays
                        .push(icedtea_registry_schema::DisplayConfig {
                            name: names[last].clone(),
                            enabled: true,
                            width: 0,
                            height: 0,
                            refresh_mhz: 0,
                            place: None,
                            // As large as it is, for one that has 1920x1080.
                            scale: 1.5,
                            transform: 0,
                        });
                    state.apply_reloaded_config(config);
                    let mut displays = state.config.displays.iter();
                    let saved = displays.find(|saved| saved.name == names[last]);
                    assert_eq!(saved.expect("saved").place, place, "{case}");
                    assert_eq!(boxes(state, &ids), was, "{case}: nothing has moved");
                }
                Does::Sizes => {
                    let output = |i: usize| runtime.output(ids[i].expect("on")).expect("there");
                    let scale = |i: usize| output(i).size().0 as f32 / at(i).width as f32;
                    let scales = on.iter().map(|i| (*i, (scale(*i) * 4.0).round() / 4.0));
                    let scales: Vec<(usize, f32)> = scales.collect();
                    // Not so small that the windows have no room.
                    let other = |scale: f32| if scale == 1.0 { 1.5 } else { 1.0 };
                    let others = scales.iter().map(|(i, scale)| (*i, other(*scale)));
                    for (i, scale) in others.chain(scales.iter().copied()) {
                        output(i).set_scale(scale).expect("scaled");
                        let heads = boxes(state, &ids).into_iter().zip(names);
                        let heads = heads.filter_map(|(is, name)| {
                            let is = is?;
                            let i = names.iter().position(|other| other == name)?;
                            let scale = output(i).size().0 as f32 / is.width as f32;
                            Some(wlr::AppliedHead {
                                x: is.x,
                                y: is.y,
                                width: 1280,
                                height: 720,
                                scale: (scale * 4.0).round() / 4.0,
                                ..head(name, true)
                            })
                        });
                        state.output_configuration_applied(heads.collect());
                        let now: Vec<_> = boxes(state, &ids).into_iter().flatten().collect();
                        assert!(is_whole(&now), "{case}: {now:?}");
                    }
                    assert_eq!(boxes(state, &ids), was, "{case}: as it began");
                }
                Does::Read => {
                    let mut config = state.config.clone();
                    config.displays = saved_displays.to_vec();
                    state.apply_reloaded_config(config);
                }
                Does::Reload if !state.displays_loaded => return,
                Does::Reload => {
                    state.arrangement.reload(&state.config.displays);
                    state.apply_saved_displays(&[]);
                }
                Does::Unplug(i) => {
                    // Nothing can be unplugged there: it is only told.
                    let Some(id) = ids[i].filter(|_| on != [i]) else {
                        return;
                    };
                    let output = runtime.output(id).expect("it is there");
                    output.disable().expect("off");
                    state.destroyed(id);
                    ids[i] = None;
                }
            }
            let saved_before = state.config.displays.clone();
            let unread = state.asked_unread.len();
            let is_request = asks.is_some();
            let mut is_changed = false;
            if let Some(asks) = asks {
                let mut heads = Vec::new();
                for (i, ((id, to), name)) in ids.iter().zip(&asks).zip(names).enumerate() {
                    // As `wlr` does it.
                    let Some(id) = *id else {
                        continue;
                    };
                    let output = runtime.output(id).expect("it is there");
                    let is_on = is_on(state, Some(id)).is_some();
                    match to {
                        Some(_) if !is_on => output.enable_with_preferred_mode().expect("on"),
                        None if is_on => output.disable().expect("off"),
                        _ => {}
                    }
                    if scale == Some(i) {
                        output.set_scale(2.0).expect("scaled");
                        if matches!(does, Does::OnScaled(_)) {
                            state.output_committed(
                                &output,
                                wlr::CommittedFields::MODE,
                                std::time::Duration::ZERO,
                            );
                        }
                    }
                    let (x, y) = to.unwrap_or_default();
                    runtime.set_output_position(id, x, y).expect("placed");
                    let is_on = to.is_some();
                    heads.push(wlr::AppliedHead {
                        x,
                        y,
                        width: if is_on { 1280 } else { 0 },
                        height: if is_on { 720 } else { 0 },
                        scale: {
                            let (is, shown) = (output.size().0, output.effective_resolution().0);
                            (is as f32 / shown.max(1) as f32 * 4.0).round() / 4.0
                        },
                        ..head(name, is_on)
                    });
                }
                let is_asked: Vec<Option<Rectangle>> = asks
                    .iter()
                    .zip(&ids)
                    .map(|(to, id)| {
                        let (x, y) = (*to)?;
                        let (_, _, width, height) = runtime.output_layout_box((*id)?)?;
                        Some(Rectangle {
                            x,
                            y,
                            width,
                            height,
                        })
                    })
                    .collect();
                state.output_configuration_applied(heads);
                let lit: Vec<Rectangle> = is_asked.iter().flatten().copied().collect();
                let now = boxes(state, &ids);
                if matches!(does, Does::Again | Does::Same | Does::Shift) {
                    // Unless there was one between them then that is off now: it has a gap.
                    if does != Does::Again || is_whole(&lit) {
                        assert_eq!(now, was, "{case}: nothing has moved");
                    }
                    let is_again = does == Does::Again && has_asked;
                    if does == Does::Same || is_again {
                        assert_eq!(state.asked_unread.len(), unread, "{case}: kept for nothing");
                    }
                    for was in &saved_before {
                        // One that was only powered off is to stay so from here on.
                        let off = icedtea_registry_schema::DisplayConfig {
                            enabled: false,
                            ..was.clone()
                        };
                        let is_as_before = |now: &icedtea_registry_schema::DisplayConfig| {
                            // Where it is starts at 0,0 from then on, and one without a mode has
                            // its own.
                            let (width, height, refresh_mhz) = match was.width {
                                0 => (now.width, now.height, now.refresh_mhz),
                                _ => (was.width, was.height, was.refresh_mhz),
                            };
                            let off = icedtea_registry_schema::DisplayConfig {
                                place: now.place,
                                width,
                                height,
                                refresh_mhz,
                                ..off.clone()
                            };
                            now.name == was.name && now.enabled == was.enabled || *now == off
                        };
                        let displays = &state.config.displays;
                        assert!(displays.iter().any(is_as_before), "{case}: {was:?}");
                    }
                }
                let is_on_again = matches!(does, Does::On(_) | Does::OnScaled(_) | Does::Blind(_));
                if !is_on_again && is_whole(&lit) {
                    assert_eq!(now, from_origin(&is_asked), "{case}: as it was asked for");
                }
                // One that is switched off changes nothing for the others.
                let is_off = matches!(does, Does::Switch(i, _) if was[i].is_some());
                is_changed = match does {
                    Does::Above | Does::Left | Does::Scale | Does::Row | Does::OnScaled(_) => true,
                    Does::Switch(..) => !is_off,
                    _ => false,
                };
                if state.displays_loaded && !matches!(does, Does::Shift | Does::Again) {
                    for (id, name) in ids.iter().zip(names) {
                        let is_there = state
                            .config
                            .displays
                            .iter()
                            .any(|saved| saved.name == *name);
                        assert!(id.is_none() || is_there, "{case}: {name} is not stored");
                    }
                }
                // Those are the last word of all that are here.
                let is_placed = !is_on_again && does != Does::Scale;
                // One that is switched on where it was told to be has no wish.
                let is_wish =
                    |(to, told): (&Option<Place>, &Option<Place>)| to.is_some() && to != told;
                has_wished = matches!(does, Does::Above | Does::Left | Does::Row)
                    && asks.iter().zip(&told).any(is_wish);
                asked = is_placed.then_some(asks);
                has_asked = state.asked_unread.len() > unread;
                state.follow_moved_outputs();
                assert_eq!(boxes(state, &ids), now, "{case}: and so it stays");
            } else if matches!(does, Does::Read | Does::Outside) {
                is_changed = true;
                asked = None;
                if does == Does::Read && has_wished {
                    let now = boxes(state, &ids);
                    assert_eq!(now, was, "{case}: that is the last word, not what is saved");
                }
            } else if does != Does::Sizes {
                assert_eq!(state.config.displays, saved_before, "{case}");
            }

            has_wished &= matches!(does, Does::Above | Does::Left | Does::Row);
            has_asked &= is_request;
            let now = boxes(state, &ids);
            // It has the scale now that somebody else has saved.
            is_changed |= now.iter().flatten().any(|is| is.width == 853);
            let lit: Vec<Rectangle> = now.iter().flatten().copied().collect();
            assert!(is_whole(&lit), "{case}: {now:?}");
            assert_eq!(now, from_origin(&now), "{case}: from 0,0 on");
            // What is saved is where those are that were on then, with their sizes. Where others
            // are goes by the sizes that they were placed with, until a login.
            let is_saved = state.config.displays != saved_before;
            if is_saved || matches!(does, Does::Same | Does::Read) {
                on_as_stored = now.iter().map(|is| is.map(|is| (is.x, is.y))).collect();
            }
            is_as_placed &= !matches!(does, Does::Scale | Does::OnScaled(_));
            let ons = on_as_stored.iter().map(Option::is_some);
            let mut is_stored_so = is_as_placed || ons.eq(now.iter().map(Option::is_some));
            if matches!(does, Does::Reload | Does::Outside) {
                is_changed |= !is_stored_so;
                (is_as_placed, is_stored_so) = (true, true);
            }
            let is_on_as = |a: &Vec<Option<Rectangle>>| {
                a.iter()
                    .map(Option::is_some)
                    .eq(now.iter().map(Option::is_some))
            };
            // Those that only get another size keep their sides.
            if matches!(does, Does::Scale | Does::OnScaled(_))
                && let Some(known) = known.iter().find(|known| is_on_as(known))
            {
                for (a, was) in known.iter().enumerate() {
                    for (b, other) in known.iter().enumerate() {
                        let (Some(was), Some(other)) = (was, other) else {
                            continue;
                        };
                        let (a, b) = (now[a].expect("on"), now[b].expect("on"));
                        if was.x + was.width <= other.x && was.y == other.y {
                            assert!(a.x < b.x, "{case}: {known:?}, {now:?}");
                        }
                    }
                }
            }
            if does == Does::Outside
                && let Some(is) = now[last]
            {
                assert_eq!(is.x, 0, "{case}: it is on the left");
            }
            let is_other = does == Does::Again && now != was;
            if is_changed || is_other || matches!(does, Does::Unplug(_)) {
                known.clear();
            }
            match known.iter().find(|known| is_on_as(known)) {
                Some(known) => assert_eq!(now, *known, "{case}: as it was before"),
                None => known.push(now.clone()),
            }
            // The order of those that nobody has moved.
            if !is_changed {
                for (a, b) in [(0, 1), (0, 2), (1, 2)] {
                    let of = |all: &[Option<Rectangle>]| Some(all[a]?.x.cmp(&all[b]?.x));
                    if let (Some(before), Some(now)) = (of(&was), of(&now)) {
                        assert_eq!(before, now, "{case}: {a} and {b}");
                    }
                }
            }
            // As it comes after a login.
            let here = ids.iter().zip(names).filter(|(id, _)| id.is_some());
            let is_stored = |name: &String| {
                let mut saved = state.config.displays.iter();
                saved.any(|saved| saved.name == *name)
            };
            // Not if somebody has saved another scale, which it has only then.
            let is_as_large = now.iter().zip(names).all(|(is, name)| {
                let mut saved = state.config.displays.iter();
                let saved = saved.find(|saved| saved.name == *name);
                is.zip(saved).is_none_or(|(is, saved)| {
                    let width = if saved.width > 0 { saved.width } else { 1920 };
                    (f64::from(width) / saved.scale) as i32 == is.width
                })
            });
            let is_rescaled = steps[..=step].iter().any(|i| DOES[*i] == Does::Bare);
            assert!(
                is_as_large || is_rescaled,
                "{case}: {:?}",
                state.config.displays
            );
            if state.displays_loaded
                && is_stored_so
                && is_as_large
                && here.clone().all(|(_, name)| is_stored(name))
            {
                let mut arrangement = Arrangement::default();
                arrangement.learn(&state.config.displays);
                let on = now.iter().zip(names);
                let on = on.filter_map(|(is, name)| Some((&**name, is.as_ref()?)));
                let sizes: Vec<_> = on.map(|(name, is)| (name, (is.width, is.height))).collect();
                let to: Vec<Place> = lit.iter().map(|is| (is.x, is.y)).collect();
                assert_eq!(arrangement.places(&sizes), to, "{case}: after a login");
            }
            let is_stored = state.displays_loaded && !matches!(does, Does::Outside);
            if is_stored && state.config.displays != saved_before {
                let displays = &state.config.displays;
                let left = displays
                    .iter()
                    .filter_map(|saved| Some(saved.place?.0))
                    .min();
                let top = displays
                    .iter()
                    .filter_map(|saved| Some(saved.place?.1))
                    .min();
                assert_eq!((left, top), (Some(0), Some(0)), "{case}: what is stored");
            }

            windows.retain(|(i, _)| now[*i].is_some());
            for (i, to) in now.iter().enumerate() {
                let Some(to) = to else {
                    continue;
                };
                let index = &state.output_ids[&ids[i].expect("on")];
                let output = &state.outputs[index];
                assert_eq!((output.geometry, output.usable), (*to, *to), "{case}: {i}");
                assert_eq!(output.told, *to, "{case}: what is told of {i}");
                let node = state.wallpaper_nodes.get(index).expect("a wallpaper");
                let node = runtime.buffer_node(*node).expect("a node");
                let is = runtime.node_position(node);
                assert_eq!(is, Some((to.x, to.y)), "{case}: the wallpaper of {i}");
                if let Some((_, id)) = windows.iter().find(|(on, _)| *on == i) {
                    let is = state.window_manager.get(*id).expect("there").geometry;
                    assert_eq!((is.x - to.x, is.y - to.y), (100, 100), "{case}: window {i}");
                }
            }
        }
    }

    #[test]
    fn nothing_is_saved_before_the_saved_displays_are_known() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = direct_registry(&dir.path().join("registry.redb"));
        let saved = || {
            // The worker thread has it done by then.
            std::thread::sleep(std::time::Duration::from_millis(500));
            icedtea_registry_schema::DisplayConfig::load_all(&registry)
                .expect("load")
                .len()
        };
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.registry = Some(registry.clone());
        state.displays_loaded = false;
        state.upsert_displays_from_heads(&[head("DP-1", true)]);
        state.spawn_config_save(&["DP-1"]);
        assert_eq!(saved(), 0);
        state.reload_config_from_disk();
        assert_eq!(saved(), 1, "and it is saved once they are");
        assert_eq!(state.config.displays.len(), 1);
    }

    /// There is no unplugging a headless output: the compositor is told that one is
    /// gone.
    #[test]
    fn any_output_is_lit_when_the_last_one_is_unplugged() {
        use wlr::{LoopHandler as _, OutputHandler as _};
        for (why, stands_in) in [
            (OffReason::PoweredOff, false),
            (OffReason::Failed, false),
            (OffReason::Disabled, true),
        ] {
            with_headless_outputs(
                3,
                |_| {},
                move |state, runtime| {
                    let mut ids: Vec<(String, wlr::OutputId)> = state
                        .output_ids
                        .iter()
                        .map(|(id, index)| (state.outputs[index].name.clone(), *id))
                        .collect();
                    ids.sort_by(|a, b| a.0.cmp(&b.0));
                    assert_eq!(ids.len(), 3);
                    let switch_off = |state: &mut State, at: usize, why| {
                        let (name, id) = ids[at].clone();
                        let output = runtime.output(id).expect("it is there");
                        output.disable().expect("off");
                        state.output_went_off(id, name, why);
                    };
                    // By its name the disabled one would be first.
                    switch_off(state, 0, OffReason::Disabled);
                    switch_off(state, 1, why);
                    state.should_stop();
                    assert_eq!(state.outputs.len(), 1, "control");
                    state.destroyed(ids[2].1);
                    assert!(state.outputs.is_empty(), "control");
                    state.should_stop();
                    let lit = match stands_in {
                        true => ids[0].1,
                        false => ids[1].1,
                    };
                    assert!(state.output_ids.contains_key(&lit), "{why:?}");
                    assert_eq!(state.outputs.len(), 1);
                    assert!(runtime.output_layout_box(lit).is_some(), "it is on");
                    assert_eq!(state.stand_in, Vec::from_iter(stands_in.then_some(lit)));
                },
            );
        }
    }

    /// The one that the user disabled went on for want of another, and now there is one.
    // Mutation check: forget that it stood in, or do not come back to it.
    #[test]
    fn an_output_that_stood_in_and_cannot_be_switched_off_is_tried_again() {
        use wlr::LoopHandler as _;
        with_headless_outputs(
            2,
            |_| {},
            move |state, _| {
                let mut ids = state.output_ids.iter();
                let (id, index) = ids.next().expect("one");
                let (id, name) = (*id, state.outputs[index].name.clone());
                state.stand_in = vec![id];
                state.cannot_disable_for_test = true;
                state.outputs_changed = true;
                state.should_stop();
                assert!(state.output_ids.contains_key(&id), "control");
                assert_eq!(state.stand_in, [id], "it is still not to be on");

                state.cannot_disable_for_test = false;
                state.should_stop();
                assert!(state.output_ids.contains_key(&id), "not at each turn");
                let (at, _) = state.relight.as_mut().expect("it is tried again");
                *at = std::time::Instant::now();
                state.should_stop();
                assert!(!state.output_ids.contains_key(&id));
                assert_eq!(state.off_outputs[&id].name, name);
                assert!(state.stand_in.is_empty() && state.relight.is_none());
            },
        );
    }

    /// All but one are saved as disabled, and none of those goes off at first.
    // Mutation check: only log that, or remember only one.
    #[test]
    fn saved_displays_that_cannot_be_switched_off_are_tried_again() {
        use wlr::LoopHandler as _;
        with_headless_outputs(
            3,
            |_| {},
            move |state, _| {
                let mut names: Vec<_> = state.outputs.values().map(|o| o.name.clone()).collect();
                names.sort();
                let heads: Vec<_> = names
                    .iter()
                    .map(|name| head(name, name == &names[0]))
                    .collect();
                state.upsert_displays_from_heads(&heads);
                state.cannot_disable_for_test = true;
                state.apply_saved_displays(&[]);
                state.should_stop();
                assert_eq!(state.outputs.len(), 3, "control");

                state.cannot_disable_for_test = false;
                let (at, _) = state.relight.as_mut().expect("it is tried again");
                *at = std::time::Instant::now();
                state.should_stop();
                let on: Vec<_> = state.outputs.values().map(|o| o.name.clone()).collect();
                assert_eq!(on, names[..1]);
                assert!(state.stand_in.is_empty() && state.relight.is_none());
            },
        );
    }

    /// As with a graphics card that is busy with the output that was unplugged.
    #[test]
    fn an_output_that_cannot_be_lit_is_tried_again_while_no_other_is_on() {
        use std::io::Read as _;
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        use wlr::{LoopHandler as _, OutputHandler as _};
        let (mut woken, wake) = std::os::unix::net::UnixStream::pair().expect("a pipe");
        woken
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("a timeout");
        with_headless_outputs(
            1,
            |state| state.config_reload_wake = Some(wake),
            move |state, runtime| {
                let (id, index) = state.output_ids.iter().next().expect("one");
                let (id, name) = (*id, state.outputs[index].name.clone());
                // A client disables it, which is refused.
                state.cannot_light_for_test.store(true, Ordering::Relaxed);
                let output = runtime.output(id).expect("it is there");
                output.disable().expect("off");
                state.output_configuration_applied(vec![head(&name, false)]);
                assert!(state.outputs.is_empty(), "it is off");

                let delay = |state: &State| state.relight.expect("it is tried again").1;
                state.should_stop();
                assert_eq!(delay(state), Duration::from_secs(1));
                state.should_stop();
                assert_eq!(delay(state), Duration::from_secs(1), "not at each turn");
                woken.read_exact(&mut [0]).expect("it wakes the loop");
                state.should_stop();
                assert_eq!(delay(state), Duration::from_secs(2));
                woken.read_exact(&mut [0]).expect("and once more");
                state.cannot_light_for_test.store(false, Ordering::Relaxed);
                state.should_stop();
                assert!(state.output_ids.contains_key(&id), "it is dark for good");
                assert!(state.relight.is_none());
            },
        );
    }

    #[test]
    fn no_two_loads_run_at_once_and_no_request_is_missed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.registry = Some(direct_registry(&dir.path().join("registry.redb")));
        state.displays_loaded = false;
        let (loaded_tx, loaded) = crossbeam_channel::unbounded();
        state.set_config_reload_sender(loaded_tx);
        state.set_config_reload_receiver(loaded.clone());
        let is_loaded = |time: f32| {
            let start = std::time::Instant::now();
            while loaded.is_empty() && start.elapsed().as_secs_f32() < time {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            loaded.len() == 1
        };
        // The second time it is not the first load any more.
        for _ in 0..2 {
            for _ in 0..3 {
                state.spawn_config_reload();
            }
            assert!(is_loaded(5.0));
            std::thread::sleep(std::time::Duration::from_millis(300));
            assert_eq!(loaded.len(), 1, "another worker");
            state.drain_config_reload();
            assert!(is_loaded(5.0), "it was asked for again");
            state.drain_config_reload();
            assert!(!is_loaded(0.5), "it goes on");
        }
    }

    /// One that fails is over as well: the next one that is asked for is read.
    // Mutation check: say nothing of a failure.
    #[test]
    fn a_load_that_fails_keeps_no_other_from_being_done() {
        let store = icedtea_registry::Store::in_memory(icedtea_registry_schema::schema()).unwrap();
        let store = std::sync::Arc::new(std::sync::Mutex::new(store));
        let fails = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let is_away = std::sync::Arc::clone(&fails);
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.registry = Some(Registry::direct_failing(store.clone(), move |_, _| {
            is_away.load(std::sync::atomic::Ordering::SeqCst)
        }));
        state.displays_loaded = true;
        let (loaded_tx, loaded) = crossbeam_channel::unbounded();
        state.set_config_reload_sender(loaded_tx);
        state.set_config_reload_receiver(loaded.clone());
        let load = |state: &mut State| {
            state.spawn_config_reload();
            let start = std::time::Instant::now();
            while loaded.is_empty() {
                assert!(start.elapsed().as_secs() < 10, "nothing comes of it");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            state.drain_config_reload();
        };
        let names = vec!["A".to_string()];
        let value = icedtea_registry::Value::StrList(names.clone());
        let direct = Registry::direct(store);
        let path = icedtea_registry_schema::workspaces::NAMES;
        direct.set(path, &value).expect("set");
        load(&mut state);
        assert_ne!(state.config.workspace_names, names);
        fails.store(false, std::sync::atomic::Ordering::SeqCst);
        load(&mut state);
        assert_eq!(state.config.workspace_names, names);
    }

    #[test]
    fn upsert_displays_skips_unnamed_head() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        let mut anon = head("ignored", true);
        anon.name = None;
        state.upsert_displays_from_heads(&[anon]);
        assert!(
            state.config.displays.is_empty(),
            "an unnamed head has no key to store"
        );
    }

    /// A direct (no-bus) registry over a temp store, for the config I/O tests.
    fn direct_registry(path: &std::path::Path) -> Registry {
        let store = icedtea_registry::Store::open(path, icedtea_registry_schema::schema())
            .expect("open the test registry");
        Registry::direct(std::sync::Arc::new(std::sync::Mutex::new(store)))
    }

    #[test]
    fn saved_displays_survive_a_load() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = direct_registry(&dir.path().join("registry.redb"));

        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.registry = Some(registry.clone());
        state.upsert_displays_from_heads(&[head("DP-1", true)]);

        icedtea_registry_schema::DisplayConfig::save_all(&registry, &state.config.displays)
            .unwrap();

        let loaded = icedtea_registry_schema::Config::load(&registry).unwrap();
        assert_eq!(loaded.displays.len(), 1, "the displays are saved");
        assert_eq!(loaded.displays[0].name, "DP-1");
        assert_eq!(loaded.displays[0].width, 1920);
        assert_eq!(loaded.displays[0].refresh_mhz, 60_000);
    }

    /// Start, reload and a display change with damaged values stored: each costs
    /// itself, and is still there afterwards.
    // Mutation check: fail the load on one, or remove the displays before saving.
    #[test]
    fn damaged_values_cost_only_themselves_at_start_and_reload() {
        use icedtea_registry_schema::{displays, keybindings, launcher};
        let store = icedtea_registry::Store::in_memory(icedtea_registry_schema::schema()).unwrap();
        let store = std::sync::Arc::new(std::sync::Mutex::new(store));
        let registry = Registry::direct(store.clone());
        let mut config = default_config();
        config.workspace_names = vec!["A".into(), "B".into()];
        config.save(&registry).unwrap();
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut before = State::new(config, tx);
        before.upsert_displays_from_heads(&[head("HDMI-1", true)]);
        icedtea_registry_schema::DisplayConfig::save_all(&registry, &before.config.displays)
            .unwrap();
        let damaged = [
            keybindings::path_for("close"),
            launcher::recency_path("foot"),
            format!("{}/DP-2", displays::ROOT),
        ];
        for path in &damaged {
            store.lock().unwrap().set_raw(path, &[250, 1]).unwrap();
        }

        let started = Config::load_or_default(&registry);
        assert_eq!(started.workspace_names, ["A", "B"], "not the defaults");
        assert!(!started.keybindings.contains_key("close"));
        assert_eq!(
            started.keybindings.len(),
            default_config().keybindings.len() - 1
        );

        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(started, tx);
        state.registry = Some(registry.clone());
        let names = icedtea_registry_schema::workspaces::NAMES;
        let three = ["A", "B", "C"].map(String::from).to_vec();
        registry
            .set(names, &icedtea_registry::Value::StrList(three.clone()))
            .unwrap();
        let (reload_tx, reload_rx) = crossbeam_channel::unbounded::<Option<Config>>();
        state.set_config_reload_sender(reload_tx);
        assert_eq!(state.apply_action("reload"), Some(()));
        let reloaded = reload_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the reload goes through")
            .expect("the settings");
        state.apply_reloaded_config(reloaded);
        assert_eq!(state.config.workspace_names, three);

        state.config.displays.clear();
        state.upsert_displays_from_heads(&[head("DP-1", true), head("DP-2", true)]);
        icedtea_registry_schema::DisplayConfig::save_all(&registry, &state.config.displays)
            .unwrap();
        let stored = Config::load(&registry).unwrap();
        let shown: Vec<_> = stored.displays.iter().map(|d| &*d.name).collect();
        assert_eq!(shown, ["DP-1", "HDMI-1"], "also the one that is away");
        assert_eq!(stored.workspace_names, three);
        for path in &damaged {
            registry.get_stored(path).expect_err("left as it was");
        }
    }

    #[test]
    fn guarded_scale_rejects_nonpositive_and_nonfinite() {
        // Review finding #12: a persisted/echoed-back `DisplayConfig.scale`
        // that is <= 0 or non-finite must not reach wlroots.
        assert_eq!(State::guarded_scale(1.0), 1.0);
        assert_eq!(State::guarded_scale(2.5), 2.5);
        assert_eq!(
            State::guarded_scale(0.0),
            1.0,
            "zero scale falls back to 1.0"
        );
        assert_eq!(
            State::guarded_scale(-2.0),
            1.0,
            "negative scale falls back to 1.0"
        );
        assert_eq!(
            State::guarded_scale(f64::NAN),
            1.0,
            "NaN scale falls back to 1.0"
        );
        assert_eq!(
            State::guarded_scale(f64::INFINITY),
            1.0,
            "inf scale falls back to 1.0"
        );
        assert_eq!(
            State::guarded_scale(f64::NEG_INFINITY),
            1.0,
            "-inf scale falls back to 1.0"
        );
        // Review finding #8: an absurdly large but finite scale is capped, not
        // passed through to overflow `96 * scale` downstream.
        assert_eq!(
            State::guarded_scale(1.0e9),
            State::MAX_OUTPUT_SCALE as f32,
            "a huge finite scale is capped at MAX_OUTPUT_SCALE"
        );
    }

    /// Review finding #8: `primary_output_scale` never returns a value that
    /// overflows the `96 * scale` DPI computation, even when the stored output
    /// scale is non-finite or absurdly large (a corrupted persisted value or a
    /// hostile `SetOutputScaleForTest`). The cast is clamped to
    /// `[1, MAX_OUTPUT_SCALE]` so `export_x11_dpi` stays well within `i32`.
    #[test]
    fn primary_output_scale_is_clamped_against_overflow() {
        let (mut state, _rx) = state_with_output(1000, 800);
        for bad in [f64::INFINITY, f64::NAN, 1.0e12, -5.0, 0.0] {
            state.outputs.get_mut(&0).unwrap().scale = bad;
            let s = state.primary_output_scale();
            assert!(
                (1..=State::MAX_OUTPUT_SCALE as i32).contains(&s),
                "scale {bad} produced out-of-range {s}"
            );
            // The exact multiplication `export_x11_dpi` performs must not overflow.
            assert!(96i32.checked_mul(s.max(1)).is_some(), "96 * {s} overflowed");
        }
    }

    #[test]
    fn only_what_is_known_to_be_safe_runs_while_locked() {
        for safe in [
            "spawn:icedtea-session suspend",
            "spawn:icedtea-session lock",
            "spawn:wpctl set-volume -l 1.5 @DEFAULT_AUDIO_SINK@ 5%+",
            "spawn:amixer -D pulse sset Master 5%-",
            "spawn:brightnessctl -d intel_backlight set 10%",
            "spawn:playerctl -p spotify play-pause",
            "spawn:playerctl --player=spotify next",
            "spawn:playerctl --player spotify play-pause",
            "spawn:playerctl -a --ignore-player vlc pause",
            "spawn:pactl --server unix:/a --client-name keys set-sink-mute 0 toggle",
            "spawn:pactl set-sink-mute @DEFAULT_SINK@ toggle",
        ] {
            assert!(is_safe_while_locked(safe), "{safe}");
        }
        for unsafe_ in [
            "spawn:icedtea-session poweroff",
            "spawn:icedtea-session logout",
            "spawn:icedtea-session",
            "spawn:playerctl open file:///secret",
            "spawn:playerctl -p play open file:///secret",
            "spawn:playerctl --player play open file:///secret",
            "spawn:playerctl --format play open file:///secret",
            "spawn:playerctl -sp play open file:///secret",
            "spawn:pactl load-module x",
            "spawn:grim",
            "spawn:foot",
            "spawn:terminal",
            "spawn:sh -c 'wpctl set-mute 1; foot'",
            "spawn:/tmp/wpctl set-volume 1 1",
            "spawn:env wpctl set-volume 1 1",
            "spawn:",
            "close",
            "quit",
            "reload",
            "workspace:2",
        ] {
            assert!(!is_safe_while_locked(unsafe_), "{unsafe_}");
        }
    }

    #[test]
    fn resolve_unique_disabled_refuses_ambiguous_names() {
        // Review finding #13: the re-enable name->id lookup must not silently
        // rehydrate an arbitrary id when two disabled outputs share a name.
        // Exercised through a plain `HashMap<u64, String>` stand-in because
        // `wlr::OutputId` cannot be constructed outside the wlr crate.
        fn named(map: &HashMap<u64, String>) -> impl Iterator<Item = (u64, &str)> {
            map.iter().map(|(id, name)| (*id, name.as_str()))
        }
        let mut disabled: HashMap<u64, String> = HashMap::new();
        disabled.insert(1, "DP-1".into());
        disabled.insert(2, "DP-2".into());

        // Unambiguous name -> its id.
        assert!(matches!(
            State::resolve_unique_disabled(named(&disabled), "DP-1"),
            DisabledLookup::Unique(1)
        ));
        // Missing name -> None.
        assert!(matches!(
            State::resolve_unique_disabled(named(&disabled), "HDMI-A-1"),
            DisabledLookup::None
        ));

        // Two disabled outputs share the empty name (the exact #15 write-side
        // collision, now on the read side): the lookup must report Ambiguous,
        // never guess an id.
        disabled.insert(3, String::new());
        disabled.insert(4, String::new());
        assert!(matches!(
            State::resolve_unique_disabled(named(&disabled), ""),
            DisabledLookup::Ambiguous
        ));

        // A single empty-named output is still unambiguous.
        let mut one_empty: HashMap<u64, String> = HashMap::new();
        one_empty.insert(9, String::new());
        assert!(matches!(
            State::resolve_unique_disabled(named(&one_empty), ""),
            DisabledLookup::Unique(9)
        ));
    }

    #[test]
    fn disable_would_strand_session_guards_the_last_output() {
        // Review finding #5 (interactive guard): refuse to disable the last
        // active output unless the same atomic apply enables another.
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        // Only output 0 active, nothing else enabling -> disabling it strands.
        assert!(state.disable_would_strand_session(0, false));
        // A head in the same batch is enabling -> safe to disable index 0.
        assert!(!state.disable_would_strand_session(0, true));
        // A second active output survives the disable -> safe.
        state.create_output(
            1,
            Rectangle {
                x: 800,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        assert!(!state.disable_would_strand_session(0, false));
    }

    #[test]
    fn a_window_off_all_outputs_is_brought_in() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        // Single 800x600 output at origin: a window centered at (1400,300)
        // sits entirely off it (simulating the output it lived on shrinking
        // away under an applied config).
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let id = state.window_manager.add_window(
            "a",
            "A",
            1,
            Rectangle {
                x: 1350,
                y: 250,
                width: 100,
                height: 100,
            },
        );

        state.arrange_layers();

        let geo = state.window_manager.get(id).expect("window").geometry;
        assert!(
            geo.x >= 0 && geo.x + geo.width <= 800 && geo.y >= 0 && geo.y + geo.height <= 600,
            "stranded window must be clamped inside the survivor output, got {geo:?}"
        );
    }

    #[test]
    fn a_window_within_reach_is_left_alone() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let onscreen = Rectangle {
            x: 100,
            y: 100,
            width: 200,
            height: 150,
        };
        let id = state.window_manager.add_window("a", "A", 1, onscreen);

        state.arrange_layers();

        assert_eq!(
            state.window_manager.get(id).expect("window").geometry,
            onscreen,
            "a window already on an output must not be moved"
        );
    }

    /// A2 task 8: the xdg-activation focus-steal policy, isolated from the
    /// handler so the table below can exercise every combination.
    #[test]
    fn activation_may_steal_focus_only_for_a_seat_backed_request_from_the_focused_window() {
        let a = WindowId(1);
        let b = WindowId(2);
        let cases = [
            // (has_seat, target_activatable, requester, focused, expected)
            (true, true, Some(a), Some(a), true),
            // No seat: the token names no seat at all, the shape a launcher
            // mints for another process to redeem later.
            (false, true, Some(a), Some(a), false),
            // Seat-backed, but the requester is not the focused window.
            (true, true, Some(b), Some(a), false),
            // Token named no (live) requesting toplevel.
            (true, true, None, Some(a), false),
            // Nothing focused at all: there is no interaction to vouch for.
            (true, true, Some(a), None, false),
            // The row the table was missing (review finding, low): a
            // seat-backed token that names no requesting toplevel, redeemed
            // with nothing focused. Both of the two conditions that could
            // still refuse it are absent, so nothing but the explicit
            // `requester.is_some()` clause stands between it and a steal.
            (true, true, None, None, false),
            (false, true, None, None, false),
            // Otherwise-perfect request, but the target is not somewhere
            // focus can land without moving the user (off the active
            // workspace, minimized, or unmapped): refused, so it is flagged
            // instead of honored into a silent no-op.
            (true, false, Some(a), Some(a), false),
            (false, false, Some(b), Some(a), false),
        ];
        for (has_seat, target_activatable, requester, focused, expected) in cases {
            assert_eq!(
                activation_may_steal_focus(has_seat, target_activatable, requester, focused),
                expected,
                "has_seat={has_seat} target_activatable={target_activatable} \
                 requester={requester:?} focused={focused:?}"
            );
        }
    }

    /// Recording a chain builds it root-first and `popup_chain` returns it
    /// deepest-last, whatever order the map iterates in.
    ///
    /// The chain order is load-bearing twice over: `reconstrain_popups`
    /// reconfigures parents before children (a child's own placement is
    /// expressed against its parent), and `dismiss` order is the protocol's
    /// reverse-creation requirement.
    ///
    /// Mutation check: drop the `sort_unstable_by_key` from `popup_chain` and
    /// this fails -- `HashMap` iteration order is not creation order.
    #[test]
    fn a_recorded_popup_chain_reports_its_root_and_orders_itself_deepest_last() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        let window = state.window_manager.add_window(
            "app",
            "t",
            1,
            Rectangle {
                x: 0,
                y: 0,
                width: 300,
                height: 200,
            },
        );

        let outer = crate::wayland::PopupKey::for_test(1);
        let inner = crate::wayland::PopupKey::for_test(2);
        let deepest = crate::wayland::PopupKey::for_test(3);
        state.record_popup(outer, PopupHost::Window(window), false);
        state.record_popup(inner, PopupHost::Popup(outer), false);
        state.record_popup(deepest, PopupHost::Popup(inner), false);

        let root = PopupRoot::Window(window);
        assert_eq!(state.popup_root(outer), Some(root));
        assert_eq!(
            state.popup_root(deepest),
            Some(root),
            "a nested popup's root is the chain's bottom, not its parent"
        );
        assert_eq!(state.popup_chain(root), vec![outer, inner, deepest]);
        assert_eq!(state.popup_count(), 3);

        // A key nobody recorded is a miss, never a panic.
        assert_eq!(
            state.popup_root(crate::wayland::PopupKey::for_test(99)),
            None
        );
        assert!(
            state
                .popup_chain(PopupRoot::Layer(wlr::LayerSurfaceId::dangling_for_test()))
                .is_empty(),
            "a root with no popups has an empty chain"
        );
    }

    /// Forgetting a popup drops it from both the map and the stack, and
    /// forgetting one nobody recorded is a no-op rather than a panic
    /// (contract §1.3: a destroy may name an id this handler was never told
    /// about).
    ///
    /// Mutation check: drop the `popup_stack.retain` from `forget_popup` and
    /// the stack-length assertion fails -- a stale key would keep answering
    /// `popup_at_point` after its popup was gone.
    #[test]
    fn forgetting_a_popup_clears_both_the_map_and_the_stack() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        let window = state.window_manager.add_window(
            "app",
            "t",
            1,
            Rectangle {
                x: 0,
                y: 0,
                width: 300,
                height: 200,
            },
        );
        let a = crate::wayland::PopupKey::for_test(1);
        let b = crate::wayland::PopupKey::for_test(2);
        state.record_popup(a, PopupHost::Window(window), false);
        state.record_popup(b, PopupHost::Popup(a), false);

        state.forget_popup(b);
        assert_eq!(state.popup_chain(PopupRoot::Window(window)), vec![a]);
        assert_eq!(state.popup_stack, vec![a]);

        state.forget_popup(crate::wayland::PopupKey::for_test(99));
        assert_eq!(state.popup_count(), 1, "an unknown key forgets nothing");

        state.forget_popup(a);
        assert_eq!(state.popup_count(), 0);
        assert!(state.popup_stack.is_empty());
    }

    /// A popup whose host this compositor does not model is dropped rather
    /// than recorded under a fabricated root -- the untrusted-client rule
    /// (contract §9: a malformed value is dropped and logged, never a panic).
    ///
    /// Mutation check: make `popup_root_of_host` return
    /// `Some(PopupRoot::Window(WindowId(0)))` on a miss and the count
    /// assertion fails.
    #[test]
    fn a_popup_on_an_unmodelled_host_is_not_recorded() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        // A parent popup that was never recorded: the client raced its own
        // destroy against the child's creation.
        state.record_popup(
            crate::wayland::PopupKey::for_test(1),
            PopupHost::Popup(crate::wayland::PopupKey::for_test(50)),
            true,
        );
        assert_eq!(state.popup_count(), 0);
        assert!(state.popup_stack.is_empty());
        assert_eq!(
            state.focus_before_popup, None,
            "a popup that was never recorded must not have parked a focus \
             restore target"
        );
    }
    /// The constraint box is the root's output `usable` rect expressed in the
    /// **root surface's own** coordinates -- contract ruling R7, and
    /// `wlr_xdg_popup_unconstrain_from_box`'s own header. For a
    /// server-decorated window that origin is the *content* rect, not the
    /// frame: the client's surface starts one title bar below the frame's top
    /// edge, so a box translated by the frame origin would let a popup ride
    /// `TITLE_BAR_HEIGHT` past the bottom of the screen.
    ///
    /// Mutation check: translate by `w.geometry` instead of
    /// `content_rect(w.geometry, ssd)` and the `y` assertion fails by exactly
    /// `TITLE_BAR_HEIGHT`.
    #[test]
    fn a_popups_constraint_box_is_the_usable_area_in_root_surface_coordinates() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        // A 30px top exclusive zone, so `usable` is genuinely smaller than
        // `geometry` and the test cannot pass by reading the wrong one.
        if let Some(output) = state.outputs.get_mut(&0) {
            output.usable = Rectangle {
                x: 0,
                y: 30,
                width: 800,
                height: 570,
            };
        }
        // "app" is not GTK-style, so `has_ssd` gives it a title bar.
        let window = state.window_manager.add_window(
            "app",
            "t",
            1,
            Rectangle {
                x: 100,
                y: 50,
                width: 300,
                height: 200,
            },
        );
        let ssd = crate::decoration::has_ssd("app", None, false);
        assert!(ssd, "this test needs a server-decorated window");
        let content = crate::decoration::content_rect(
            Rectangle {
                x: 100,
                y: 50,
                width: 300,
                height: 200,
            },
            ssd,
        );

        let popup = crate::wayland::PopupKey::for_test(1);
        state.record_popup(popup, PopupHost::Window(window), false);
        assert_eq!(
            state.popup_constraint_box(popup),
            Some(Rectangle {
                x: 0 - content.x,
                y: 30 - content.y,
                width: 800,
                height: 570,
            })
        );

        // A nested popup is constrained against the same root, not against
        // its immediate parent.
        let nested = crate::wayland::PopupKey::for_test(2);
        state.record_popup(nested, PopupHost::Popup(popup), false);
        assert_eq!(
            state.popup_constraint_box(nested),
            state.popup_constraint_box(popup)
        );

        // An unrecorded key, and a popup whose output vanished, are misses.
        assert_eq!(
            state.popup_constraint_box(crate::wayland::PopupKey::for_test(99)),
            None
        );
        state.outputs.remove(&0);
        assert_eq!(state.popup_constraint_box(popup), None);
    }

    /// `popup_at_point` searches the stack back to front, so the newest popup
    /// over a point wins, and answers nothing at all while the session is
    /// locked.
    ///
    /// Mutation check: drop the `.rev()` and the "topmost wins" assertion
    /// fails; drop the `session_locked` gate and the locked assertion fails.
    #[test]
    fn popup_at_point_finds_the_topmost_mapped_popup_and_nothing_while_locked() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let window = state.window_manager.add_window(
            "app",
            "t",
            1,
            Rectangle {
                x: 100,
                y: 50,
                width: 300,
                height: 200,
            },
        );
        let ssd = crate::decoration::has_ssd("app", None, false);
        let content = crate::decoration::content_rect(
            Rectangle {
                x: 100,
                y: 50,
                width: 300,
                height: 200,
            },
            ssd,
        );

        let under = crate::wayland::PopupKey::for_test(1);
        let over = crate::wayland::PopupKey::for_test(2);
        let unmapped = crate::wayland::PopupKey::for_test(3);
        for key in [under, over, unmapped] {
            state.record_popup(key, PopupHost::Window(window), false);
        }
        // All three cover the same root-surface rect; only the first two are
        // mapped.
        let rect = Rectangle {
            x: 10,
            y: 10,
            width: 40,
            height: 40,
        };
        for key in [under, over] {
            if let Some(entry) = state.popups.get_mut(&key) {
                entry.mapped = true;
                entry.geometry = rect;
            }
        }
        if let Some(entry) = state.popups.get_mut(&unmapped) {
            entry.geometry = rect;
        }

        // Frame space: the root surface's origin plus the popup's own offset.
        let inside = (content.x + 20, content.y + 20);
        assert_eq!(
            state.popup_at_point(inside),
            Some(over),
            "the newest popup over the point wins"
        );
        assert_eq!(
            state.popup_at_point((content.x + 200, content.y + 200)),
            None,
            "a point outside every popup hits nothing"
        );

        // Unmapping the top one hands the point to the one below it, not to
        // the unmapped third.
        if let Some(entry) = state.popups.get_mut(&over) {
            entry.mapped = false;
        }
        assert_eq!(state.popup_at_point(inside), Some(under));

        state.session_locked = true;
        assert_eq!(
            state.popup_at_point(inside),
            None,
            "no popup answers input while the session is locked"
        );
    }

    /// Hostile positioner geometry never panics.
    ///
    /// Every number in a `PopupEntry::geometry` originates in an
    /// `xdg_positioner` the client wrote, so `i32::MIN`/`i32::MAX` extents and
    /// origins are reachable from a malicious client, and so is a root whose
    /// own geometry is degenerate. Contract §9: a malformed value is dropped,
    /// never a panic -- in particular the coordinate translation
    /// `point - origin` must not overflow.
    ///
    /// Mutation check: replace the `saturating_sub` in `popup_at_point` with
    /// `-` and this test panics with "attempt to subtract with overflow" in a
    /// debug build.
    #[test]
    fn hostile_popup_geometry_never_panics() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.create_output(
            0,
            Rectangle {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        );
        let window = state.window_manager.add_window(
            "app",
            "t",
            1,
            Rectangle {
                x: i32::MIN,
                y: i32::MIN,
                width: 1,
                height: 1,
            },
        );
        let popup = crate::wayland::PopupKey::for_test(1);
        state.record_popup(popup, PopupHost::Window(window), false);
        if let Some(entry) = state.popups.get_mut(&popup) {
            entry.mapped = true;
            entry.geometry = Rectangle {
                x: i32::MIN,
                y: i32::MAX,
                width: i32::MIN,
                height: i32::MAX,
            };
        }

        for point in [
            (0, 0),
            (i32::MIN, i32::MIN),
            (i32::MAX, i32::MAX),
            (i32::MIN, i32::MAX),
        ] {
            let _ = state.popup_at_point(point);
        }
        let _ = state.popup_constraint_box(popup);
        let _ = state.popup_chain(PopupRoot::Window(window));
    }
    /// A grabbing chain parks its root and hands focus back to it when the
    /// last popup dies -- to the **parent**, not to whatever the pointer
    /// wandered onto while the menu was up (spec §2: "on destroy, focus
    /// returns to the parent, not the pointer position").
    ///
    /// Mutation check: delete the `restore_focus_after_popups()` call from
    /// `popup_destroyed` and the final `focused_id()` assertion reports `b`.
    #[test]
    fn a_grabbing_chains_end_returns_focus_to_its_root_not_to_the_pointer() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        let a = state.window_manager.add_window(
            "a.app",
            "a",
            1,
            Rectangle {
                x: 0,
                y: 0,
                width: 200,
                height: 200,
            },
        );
        let b = state.window_manager.add_window(
            "b.app",
            "b",
            2,
            Rectangle {
                x: 300,
                y: 0,
                width: 200,
                height: 200,
            },
        );
        state.window_manager.focus(a);

        let outer = crate::wayland::PopupKey::for_test(1);
        let inner = crate::wayland::PopupKey::for_test(2);
        state.record_popup(outer, PopupHost::Window(a), true);
        state.record_popup(inner, PopupHost::Popup(outer), false);
        assert_eq!(
            state.focus_before_popup, None,
            "asking for a grab is not getting the keyboard"
        );
        state.popup_took_keyboard(outer);
        assert_eq!(
            state.focus_before_popup,
            Some(PopupRoot::Window(a)),
            "the chain's first, grabbing popup parks its root"
        );

        // While the chain is up, something else takes model focus -- the
        // click that dismisses it lands on another window.
        state.window_manager.focus(b);
        state.focus_at_popup = state.model_focus();
        assert_eq!(state.focused_id(), Some(b));

        // The chain unwinds deepest-first, as the protocol requires.
        state.popup_destroyed_for_test(inner);
        assert_eq!(
            state.focused_id(),
            Some(b),
            "focus is restored only when the chain has fully emptied"
        );
        state.popup_destroyed_for_test(outer);
        assert_eq!(state.focused_id(), Some(a));
        assert_eq!(
            state.focus_before_popup, None,
            "the restore target is taken, so a later chain cannot inherit it"
        );
    }

    /// A non-grabbing chain never moves keyboard focus -- not when it opens,
    /// and not when it ends (contract deviation D3).
    ///
    /// Mutation check: park `focus_before_popup` unconditionally in
    /// `record_popup` (drop the `grabbing &&`) and the final assertion
    /// reports `a`.
    #[test]
    fn a_non_grabbing_chain_never_moves_focus_at_either_end() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        let a = state.window_manager.add_window(
            "a.app",
            "a",
            1,
            Rectangle {
                x: 0,
                y: 0,
                width: 200,
                height: 200,
            },
        );
        let b = state.window_manager.add_window(
            "b.app",
            "b",
            2,
            Rectangle {
                x: 300,
                y: 0,
                width: 200,
                height: 200,
            },
        );
        state.window_manager.focus(b);

        let popup = crate::wayland::PopupKey::for_test(1);
        state.record_popup(popup, PopupHost::Window(a), false);
        assert_eq!(state.focus_before_popup, None);
        assert_eq!(state.focused_id(), Some(b), "opening moved nothing");

        state.popup_destroyed_for_test(popup);
        assert_eq!(state.focused_id(), Some(b), "closing moved nothing");
    }

    /// A root's death takes its whole popup chain with it, however many
    /// per-popup destroys the library gets round to delivering.
    ///
    /// Mutation check: delete the `forget_popups_of_root` call from
    /// `forget_toplevel` and `popup_count()` stays at 2.
    #[test]
    fn a_dying_root_prunes_every_popup_under_it() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        let window = state.window_manager.add_window(
            "app",
            "t",
            1,
            Rectangle {
                x: 0,
                y: 0,
                width: 200,
                height: 200,
            },
        );
        let toplevel = crate::wayland::ToplevelKey::for_test(1);
        state.wayland.bind(window, toplevel);
        let outer = crate::wayland::PopupKey::for_test(1);
        let inner = crate::wayland::PopupKey::for_test(2);
        state.record_popup(outer, PopupHost::Window(window), true);
        state.record_popup(inner, PopupHost::Popup(outer), false);
        state.popup_took_keyboard(outer);
        assert_eq!(state.popup_count(), 2);

        state.forget_toplevel(toplevel);
        assert_eq!(state.popup_count(), 0);
        assert!(state.popup_stack.is_empty());
        assert_eq!(
            state.focus_before_popup, None,
            "a restore target whose root is gone is dropped, not left to \
             re-focus a dead window"
        );

        // And a layer root behaves the same way.
        let layer = wlr::LayerSurfaceId::dangling_for_test();
        state.layers.insert(
            layer,
            LayerEntry {
                output: NO_OUTPUT,
                sequence: 0,
                layer: wlr::Layer::Top,
                anchor: wlr::Anchor {
                    top: false,
                    bottom: false,
                    left: false,
                    right: false,
                },
                exclusive: 0,
                size: (0, 0),
                interactive: false,
                mapped: false,
                last_configured: None,
                margin: (0, 0, 0, 0),
            },
        );
        let on_panel = crate::wayland::PopupKey::for_test(3);
        state.record_popup(on_panel, PopupHost::Layer(layer), false);
        assert_eq!(state.popup_count(), 1);
        wlr::ToplevelHandler::layer_surface_destroyed(&mut state, layer);
        assert_eq!(state.popup_count(), 0);
    }

    /// M7: the touch notification handlers drive `touch_active` -- down
    /// sets it, up re-derives it (no runtime in a unit test reads "no
    /// points"), cancel clears it.
    #[test]
    fn touch_handlers_drive_touch_active() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        assert!(!state.touch_active, "no touch down yet");
        wlr::SeatHandler::touch_down(&mut state, wlr::TouchId::dangling_nth_for_test(0));
        assert!(state.touch_active, "down must mark touch active");
        wlr::SeatHandler::touch_up(&mut state, wlr::TouchId::dangling_nth_for_test(0));
        assert!(
            !state.touch_active,
            "up with no live points must clear touch active"
        );
        wlr::SeatHandler::touch_down(&mut state, wlr::TouchId::dangling_nth_for_test(1));
        wlr::SeatHandler::touch_cancelled(&mut state);
        assert!(
            !state.touch_active,
            "cancel must clear touch active unconditionally"
        );
    }

    /// M7: gesture began/ended forward to the event feed in order with
    /// their phases intact -- began maps to `GestureBegan`, ended to
    /// `GestureEnded`, and an unknown (dangling) id changes nothing about
    /// that mapping.
    #[test]
    fn gesture_handlers_emit_phases_in_order() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        wlr::SeatHandler::gesture_began(&mut state, wlr::GestureId::dangling_nth_for_test(0));
        wlr::SeatHandler::gesture_ended(&mut state, wlr::GestureId::dangling_nth_for_test(0));
        let got: Vec<Event> = vec![
            rx.try_recv().expect("began").event,
            rx.try_recv().expect("ended").event,
        ];
        assert_eq!(
            got,
            vec![Event::GestureBegan, Event::GestureEnded],
            "phases must forward began-before-ended and intact"
        );
        assert!(rx.try_recv().is_err(), "nothing else may be emitted");
    }

    /// M7: the switch fold maps the hardware pair to the lid reading --
    /// lid+on is closed, lid+off is open, and any non-lid switch reads
    /// open regardless of position.
    #[test]
    fn apply_switch_toggle_maps_type_and_position_to_lid_closed() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.apply_switch_toggle(wlr::SwitchType::Lid, true);
        state.apply_switch_toggle(wlr::SwitchType::TabletMode, true);
        state.apply_switch_toggle(wlr::SwitchType::Lid, false);
        let got: Vec<Event> = (0..3)
            .map(|_| rx.try_recv().expect("switch event").event)
            .collect();
        assert_eq!(
            got,
            vec![
                Event::SwitchToggled { lid_closed: true },
                Event::SwitchToggled { lid_closed: false },
                Event::SwitchToggled { lid_closed: false },
            ]
        );
    }

    /// M7: the live switch handler without a runtime stays silent -- it
    /// cannot resolve the toggle's type, and guessing would emit a
    /// possibly-wrong lid signal. (Production always has a runtime on this
    /// path; only unit tests drive it without one.)
    #[test]
    fn switch_toggled_without_a_runtime_emits_nothing() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        wlr::SeatHandler::switch_toggled(&mut state, wlr::SwitchId::dangling_nth_for_test(0), true);
        assert!(
            rx.try_recv().is_err(),
            "an unresolvable toggle must stay silent"
        );
        assert!(
            !state.session_locked,
            "a switch must never drive the session lock flag"
        );
    }

    /// M8: tablet tool/pad notifications without a runtime stay silent --
    /// the ids are opaque (no per-tool state readers on the crate side) and
    /// wlroots forwards no tool/pad traffic itself (delivery needs
    /// compositor-driven `wlr_send_tablet_v2_*`, no safe wrapper yet), so
    /// there is nothing truthful to do here; guessing would only invent
    /// behavior. Dangling ids must be harmless.
    #[test]
    fn tablet_notifications_without_a_runtime_emit_nothing() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        wlr::SeatHandler::tablet_tool_event(
            &mut state,
            wlr::TabletToolId::dangling_nth_for_test(0),
        );
        wlr::SeatHandler::tablet_pad_event(&mut state, wlr::TabletPadId::dangling_nth_for_test(0));
        assert!(
            rx.try_recv().is_err(),
            "tablet notifications must stay silent"
        );
    }

    /// M7: pointer motion records the shell-facing cursor mirror -- a
    /// position and (with no runtime to read an image from) a visible
    /// cursor. The constraint gate stays open without a runtime: there is
    /// no live constraint to lock on.
    #[test]
    fn pointer_motion_records_the_cursor_mirror() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        assert_eq!(state.cursor_pos, None);
        assert!(!state.cursor_visible);
        state.pointer_motion(12.0, 34.0, 1);
        assert_eq!(state.cursor_pos, Some((12, 34)));
        assert!(state.cursor_visible);
        assert!(!state.pointer_locked_for_focus());
    }

    /// M7: `GetState` carries the input mirrors (cursor + touch) the shell
    /// renders and holds.
    #[test]
    fn get_state_carries_the_input_mirrors() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut state = State::new(default_config(), tx);
        state.cursor_visible = true;
        state.cursor_pos = Some((7, 9));
        state.touch_active = true;
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        state.handle_command(crate::dbus::DbCommand::GetState(reply_tx));
        let snap = reply_rx.try_recv().expect("GetState reply");
        assert!(snap.cursor_visible);
        assert_eq!(snap.cursor_pos, Some((7, 9)));
        assert!(snap.touch_active);
        // The enrichment is a pure read: nothing new was queued behind it.
        assert!(rx.try_recv().is_err());
    }
}
