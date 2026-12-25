//! The GTK-free core of the Displays page: what the user has set, what the page shows
//! of it, and the mode/rect helpers the canvas and the control panel both read.
//!
//! Moved verbatim out of the old `pages/displays.rs` (M5 contract §2.1) with
//! its twelve tests. Nothing here knows about a toolkit: `Head`/`HeadEdit`
//! come from `crate::outputs`, `Rect`/`View` from `displays_canvas`.

use std::collections::BTreeMap;

use crate::outputs::{Head, HeadEdit, Mode, ModeRequest};
use crate::pages::displays::controls::{reads_as, scale_of};
use crate::pages::displays_canvas::{self, Rect, View, head_rect};

/// How far (canvas px) the pointer goes before a click is a drag.
pub const DRAG_THRESHOLD: f64 = 3.0;
/// Canvas padding (canvas px) kept clear around the scaled monitor layout.
pub const CANVAS_MARGIN: f64 = 16.0;
/// How close (layout px) a dragged edge must come before it snaps.
pub const SNAP_THRESHOLD: f64 = 40.0;

/// The eight transform choices the UI exposes (raw `wl_output.transform`,
/// 0-7). The upper four are the flipped (mirrored) variants; exposing them all
/// means a head that arrives already flipped (raw 4-7) shows its true transform
/// and an unrelated edit does not silently drop the flip back to Normal. (#8)
pub const TRANSFORM_LABELS: [&str; 8] = [
    "Normal",
    "90\u{b0}",
    "180\u{b0}",
    "270\u{b0}",
    "Flipped",
    "Flipped 90\u{b0}",
    "Flipped 180\u{b0}",
    "Flipped 270\u{b0}",
];
pub const TRANSFORM_VALUES: [i32; 8] = [0, 1, 2, 3, 4, 5, 6, 7];

/// What the user has set of an output. The rest of it is as it is on, or comes of what is set.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Wish {
    pub enabled: Option<bool>,
    pub mode: Option<ModeRequest>,
    /// As it was typed.
    pub scale: Option<f64>,
    pub transform: Option<i32>,
    /// Where it was dragged to.
    pub place: Option<(i32, i32)>,
}

impl Wish {
    /// Forget what is the same in `other`.
    fn forget(&mut self, other: &Wish) {
        fn forget<T: PartialEq>(one: &mut Option<T>, other: &Option<T>) {
            if one == other {
                *one = None;
            }
        }
        forget(&mut self.enabled, &other.enabled);
        forget(&mut self.mode, &other.mode);
        forget(&mut self.scale, &other.scale);
        forget(&mut self.transform, &other.transform);
        forget(&mut self.place, &other.place);
    }
}

/// Some of the heads by name, and where each is.
pub type Places = BTreeMap<String, Rect>;

/// All that the user has set and that is not applied yet.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Wishes {
    pub heads: BTreeMap<String, Wish>,
    /// The arrangement that the last drag has made. It counts while a head has a place in its
    /// wish.
    pub placed: Places,
    /// What was on then. Once something else is, only the dragged ones are where they were put.
    pub seen: Option<Places>,
}

/// Everything the page mutates as the user drags and edits. `heads` is the
/// last snapshot the compositor sent; what the page shows of them is [`edits`].
#[derive(Clone)]
pub struct DisplaysState {
    pub heads: Vec<Head>,
    pub wishes: Wishes,
    pub selected: Option<usize>,
    /// The wishes of the Apply that is under way. The compositor answers one that somebody else
    /// came before with a cancellation, so there is none any more once it tells of a change.
    pub submitted: Option<Wishes>,
    /// The layout→canvas mapping from the last draw, reused for drag maths.
    pub view: View,
    pub drag: Option<Drag>,
    /// Option lists backing the resolution/refresh dropdowns for the selected
    /// head, so a dropdown index maps back to a concrete value.
    pub res_options: Vec<(i32, i32)>,
    pub refresh_options: Vec<i32>,
}

impl DisplaysState {
    pub fn new() -> Self {
        DisplaysState {
            heads: Vec::new(),
            wishes: Wishes::default(),
            selected: None,
            submitted: None,
            view: View {
                scale: 1.0,
                off_x: CANVAS_MARGIN,
                off_y: CANVAS_MARGIN,
            },
            drag: None,
            res_options: Vec::new(),
            refresh_options: Vec::new(),
        }
    }

    /// What the user has set of the head `idx`.
    pub fn wish(&mut self, idx: usize) -> &mut Wish {
        let name = self.heads[idx].name.clone();
        self.wishes.heads.entry(name).or_default()
    }
}

impl Default for DisplaysState {
    fn default() -> Self {
        DisplaysState::new()
    }
}

/// An in-flight canvas drag. The GTK page held this implicitly inside a
/// `GestureDrag`; on the Elm loop it is model state, so P4's
/// `HeadDragBegan`/`HeadDragged`/`HeadDragEnded` arms have somewhere to put it.
///
/// `origin` is the canvas-space press point, `start` the dragged head's layout
/// position when the press landed — the drag is always computed from the press,
/// never accumulated, so a dropped motion event cannot make the head drift.
#[derive(Clone, Debug, PartialEq)]
pub struct Drag {
    /// Index into `DisplaysState::heads`.
    pub head: usize,
    pub origin: (f64, f64),
    pub start: (i32, i32),
    /// Where all were placed is again as it was in this when it ends where it began.
    pub before: Wishes,
    /// Where the pointer has it, if that is a drag yet. It goes [beside](place) the others.
    pub at: Option<Rect>,
}

/// A fresh edit mirroring a head's current state — the baseline the controls
/// mutate away from.
pub fn baseline_edit(h: &Head) -> HeadEdit {
    HeadEdit {
        name: h.name.clone(),
        enabled: h.enabled,
        mode: h.current_mode.map(|m| ModeRequest {
            width: m.width,
            height: m.height,
            refresh_mhz: m.refresh_mhz,
        }),
        position: Some((h.x, h.y)),
        scale: Some(h.scale),
        transform: Some(h.transform),
    }
}

/// Whether applying `edit` would change anything of a head that is, or will be, as in `is`.
/// One that is off and stays so is nowhere, and has no size. Two scales that read the same are
/// the same.
pub fn differs(edit: &HeadEdit, is: &HeadEdit) -> bool {
    let scale = match (edit.scale, is.scale) {
        (Some(one), Some(other)) if reads_as(one) == reads_as(other) => edit.scale,
        _ => is.scale,
    };
    let is_same = *edit
        == HeadEdit {
            scale,
            ..is.clone()
        };
    (edit.enabled || is.enabled) && !is_same
}

/// What the page shows of each head, which is what an Apply asks for.
pub fn edits(st: &DisplaysState) -> Vec<HeadEdit> {
    edits_of(&st.heads, &st.wishes)
}

/// What an Apply asks for: the [`edits`], but all of them shifted so that they start at 0,0. The
/// compositor does the same with what it is asked for.
pub fn request(st: &DisplaysState) -> Vec<HeadEdit> {
    from_origin(edits(st)).0
}

/// The edits shifted so that those that are on start at 0,0, and by how much that is.
fn from_origin(mut edits: Vec<HeadEdit>) -> (Vec<HeadEdit>, (i32, i32)) {
    let on = || edits.iter().filter(|edit| edit.enabled);
    let places = || on().filter_map(|edit| edit.position);
    let left = places().map(|(x, _)| x).min().unwrap_or_default();
    let top = places().map(|(_, y)| y).min().unwrap_or_default();
    let by = (-left, -top);
    for edit in edits.iter_mut().filter(|edit| edit.enabled) {
        edit.position = edit.position.map(|place| shifted(place, by));
    }
    (edits, by)
}

fn shifted((x, y): (i32, i32), (right, down): (i32, i32)) -> (i32, i32) {
    (x.saturating_add(right), y.saturating_add(down))
}

/// By how much all heads have moved that were on in `was`, and are in `is`. If that is not the
/// same for all it is no shift.
fn shift(was: &[Head], is: &[Head]) -> (i32, i32) {
    let on = is.iter().filter(|head| head.enabled);
    let mut moves = on.filter_map(|head| {
        let mut was = was.iter().filter(|was| was.enabled);
        let was = was.find(|was| was.name == head.name)?;
        Some((head.x.saturating_sub(was.x), head.y.saturating_sub(was.y)))
    });
    let first = moves.next().unwrap_or_default();
    match moves.all(|by| by == first) {
        true => first,
        false => (0, 0),
    }
}

/// All is told from another place on: what was dragged goes along.
fn shift_wishes(wishes: &mut Wishes, by: (i32, i32)) {
    for wish in wishes.heads.values_mut() {
        wish.place = wish.place.map(|place| shifted(place, by));
    }
    let seen = wishes.seen.iter_mut().flat_map(BTreeMap::values_mut);
    for rect in wishes.placed.values_mut().chain(seen) {
        rect.x += f64::from(by.0);
        rect.y += f64::from(by.1);
    }
}

/// What the edits are changes of: the Apply that is under way, or else what is on.
pub fn applied_edits(st: &DisplaysState) -> Vec<HeadEdit> {
    edits_of(
        &st.heads,
        st.submitted.as_ref().unwrap_or(&Wishes::default()),
    )
}

/// Whether there is anything to apply, or to take back.
pub fn is_edited(st: &DisplaysState) -> bool {
    let is = applied_edits(st);
    edits(st)
        .iter()
        .zip(&is)
        .any(|(edit, is)| differs(edit, is))
}

/// What becomes of the `heads` with the `wishes`. It goes by nothing else.
pub fn edits_of(heads: &[Head], wishes: &Wishes) -> Vec<HeadEdit> {
    let mut edits = sized(heads, wishes);
    let places = arrangement(heads, wishes, &edits);
    for edit in &mut edits {
        if let Some(rect) = places.get(&edit.name) {
            edit.position = Some((rect.x.round() as i32, rect.y.round() as i32));
        }
    }
    edits
}

/// The same, but each head where it is on.
fn sized(heads: &[Head], wishes: &Wishes) -> Vec<HeadEdit> {
    let edit = |head: &Head| {
        let live = baseline_edit(head);
        let Some(wish) = wishes.heads.get(&head.name) else {
            return live;
        };
        let enabled = wish.enabled.unwrap_or(head.enabled);
        // One that is switched on needs one.
        let default = || default_mode_for(head).filter(|_| enabled && !head.enabled);
        HeadEdit {
            enabled,
            mode: wish.mode.or(live.mode).or_else(default),
            scale: Some(wish.scale.map_or(head.scale, |typed| scale_of(head, typed))),
            transform: wish.transform.or(live.transform),
            ..live
        }
    };
    heads.iter().map(edit).collect()
}

/// Where the heads go that have the sizes of `edits`: as they are on, or as the last drag has left
/// them. One that is switched off keeps its place among the others for when it is on again, with
/// the size that it is on with. One that was in no arrangement goes where it was last on, or beside
/// the others if one is there. What a drag or a switch leaves between them closes up.
fn arrangement(heads: &[Head], wishes: &Wishes, edits: &[HeadEdit]) -> Places {
    let live = places_on(heads);
    let rects: Vec<Rect> = live.values().copied().collect();
    let was_joined = displays_canvas::joined(&rects, None) == rects;
    let is_dragged = |name: &String| wishes.heads.get(name).is_some_and(|w| w.place.is_some());
    let on: Places = (heads.iter().zip(edits))
        .filter(|(_, edit)| edit.enabled)
        .map(|(head, edit)| (head.name.clone(), rect_of(head, edit)))
        .collect();
    // It has another size only once it is on.
    let now = |(name, rect): (&String, &Rect)| {
        let size = on.get(name).unwrap_or(rect);
        Rect::new(rect.x, rect.y, size.w, size.h)
    };
    let base = if !wishes.heads.keys().any(is_dragged) {
        live
    } else if wishes.seen.as_ref() == Some(&live) {
        wishes.placed.clone()
    } else {
        let is_there = |name: &String| on.contains_key(name) && !is_dragged(name);
        let there = live.into_iter().filter(|(name, _)| is_there(name));
        let dragged = wishes.placed.iter().filter(|(name, _)| is_dragged(name));
        let dragged = dragged.map(|to| (to.0.clone(), now(to))).collect();
        displays_canvas::put_among(there.collect(), &wishes.placed, dragged)
    };
    let now: Vec<Rect> = base.iter().map(now).collect();
    let rects: Vec<Rect> = base.values().copied().collect();
    let rects = displays_canvas::arranged(&rects, &now);
    let mut places: Places = base.into_keys().zip(rects).collect();
    let mut there: Vec<Rect> = (places.iter())
        .filter(|(name, _)| on.contains_key(*name))
        .map(|(_, rect)| *rect)
        .collect();
    for (name, rect) in &on {
        let (name, rect) = (name.clone(), *rect);
        if places.contains_key(&name) {
            continue;
        }
        let is_free = !there.iter().any(|other| rect.is_over(other));
        let beside = displays_canvas::nearest_fit(rect, &there).filter(|_| !is_free);
        let rect = beside.unwrap_or(rect);
        there.push(rect);
        places.insert(name, rect);
    }
    if was_joined || wishes.heads.keys().any(is_dragged) {
        close_up(&mut places, |name| on.contains_key(name), None);
    }
    places
}

/// Have those of `places` that are on next to each other. The one called `fixed` stays.
fn close_up(places: &mut Places, is_on: impl Fn(&String) -> bool, fixed: Option<&String>) {
    let on: Vec<&String> = places.keys().filter(|name| is_on(name)).collect();
    let fixed = on.iter().position(|name| Some(*name) == fixed);
    let rects: Vec<Rect> = on.iter().map(|name| places[*name]).collect();
    let rects = displays_canvas::joined(&rects, fixed);
    let on: Places = on.into_iter().cloned().zip(rects).collect();
    places.extend(on);
}

/// The heads that are on, and where.
fn places_on(heads: &[Head]) -> Places {
    let on = heads.iter().filter(|head| head.enabled);
    on.map(|head| (head.name.clone(), rect_of(head, &baseline_edit(head))))
        .collect()
}

/// Where the head `idx` goes that the user drags to `at`: next to another one that is on.
pub fn beside(st: &DisplaysState, idx: usize, at: (f64, f64)) -> Option<(i32, i32)> {
    let (rects, enabled) = all_rects(st);
    let dragged = Rect::new(at.0, at.1, rects[idx].w, rects[idx].h);
    let others = rects.into_iter().zip(enabled).enumerate();
    let others: Vec<Rect> = others
        .filter(|(i, (_, enabled))| *enabled && *i != idx)
        .map(|(_, (rect, _))| rect)
        .collect();
    displays_canvas::dropped(dragged, &others, SNAP_THRESHOLD)
}

/// Where a head can go by the name of another one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
    Above,
    Below,
}

/// A place at a side of the head `of`, with the corners that both have in common at the top, or
/// at the left.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spot {
    pub side: Side,
    pub of: usize,
    /// The upper left corner of a head that is there.
    pub at: (f64, f64),
}

/// The places for the head `idx`: at each side of each other one that is on.
pub fn spots(st: &DisplaysState, idx: usize) -> Vec<Spot> {
    let (rects, enabled) = all_rects(st);
    let Some(it) = rects.get(idx) else {
        return Vec::new();
    };
    let others = rects.iter().zip(enabled).enumerate();
    let others = others.filter(|(of, (_, is_on))| *is_on && *of != idx);
    let sides = others.flat_map(|(of, (other, _))| {
        [
            (Side::Left, (other.x - it.w, other.y)),
            (Side::Right, (other.x + other.w, other.y)),
            (Side::Above, (other.x, other.y - it.h)),
            (Side::Below, (other.x, other.y + other.h)),
        ]
        .map(|(side, at)| Spot { side, of, at })
    });
    sides.collect()
}

/// Which of the [`spots`] the head `idx` is at, if it is at one.
pub fn spot_of(st: &DisplaysState, idx: usize) -> Option<usize> {
    let at = *all_rects(st).0.get(idx)?;
    let is_there = |spot: &Spot| (spot.at.0 - at.x).abs() < 0.5 && (spot.at.1 - at.y).abs() < 0.5;
    spots(st, idx).iter().position(is_there)
}

/// The user drags the head `idx`, which is on, to `at`, which is [`beside`] the others, and has
/// all of them as they are shown then.
pub fn place(st: &mut DisplaysState, idx: usize, at: (i32, i32)) {
    let mut edits = edits(st);
    let mut placed = arrangement(&st.heads, &st.wishes, &edits);
    edits[idx].position = Some(at);
    let dragged = rect_of(&st.heads[idx], &edits[idx]);
    placed.insert(edits[idx].name.clone(), dragged);
    let is_on = |name: &String| edits.iter().any(|edit| edit.enabled && edit.name == *name);
    close_up(&mut placed, is_on, Some(&edits[idx].name));
    let on = placed.iter().filter(|(name, _)| is_on(name));
    let on: Vec<Rect> = on.map(|(_, rect)| *rect).collect();
    // One that is off does not come back where there is another one now.
    placed.retain(|name, rect| is_on(name) || !on.iter().any(|on| rect.is_over(on)));
    st.wishes.placed = placed;
    st.wishes.seen = Some(places_on(&st.heads));
    st.wish(idx).place = Some(at);
}

/// Forget the wishes that `were` applied, or refused. What the user has set since stays.
pub fn forget(wishes: &mut Wishes, were: &Wishes) {
    for (name, wish) in &mut wishes.heads {
        if let Some(was) = were.heads.get(name) {
            wish.forget(was);
        }
    }
}

/// Forget the wishes that are how it is on.
pub fn settle(heads: &[Head], wishes: &mut Wishes) {
    for head in heads {
        let Some(wish) = wishes.heads.get_mut(&head.name) else {
            continue;
        };
        let live = baseline_edit(head);
        let is_scale = |scale: &f64| reads_as(*scale) == reads_as(head.scale);
        wish.forget(&Wish {
            enabled: Some(head.enabled),
            mode: live.mode,
            scale: wish.scale.filter(is_scale),
            transform: live.transform,
            place: None,
        });
    }
    // One is where it was put, if it is there as well without that.
    for head in heads {
        let mut without = wishes.clone();
        without.seen = None;
        if let Some(wish) = without.heads.get_mut(&head.name) {
            wish.place = None;
        }
        if edits_of(heads, &without) == edits_of(heads, wishes)
            && let Some(wish) = wishes.heads.get_mut(&head.name)
        {
            wish.place = None;
        }
    }
}

/// An Apply of the wishes that were `submitted` is done. The heads are told next. Until then they
/// are known to be like this.
pub fn accept(st: &mut DisplaysState, submitted: &Wishes) {
    let (edits, by) = from_origin(edits_of(&st.heads, submitted));
    for (head, edit) in st.heads.iter_mut().zip(&edits) {
        *head = applied_to(head, edit);
        if !head.enabled {
            (head.x, head.y) = shifted((head.x, head.y), by);
        }
    }
    forget(&mut st.wishes, submitted);
    shift_wishes(&mut st.wishes, by);
    // What was dragged since was so among all of this.
    st.wishes.seen = Some(places_on(&st.heads));
}

/// It was refused.
pub fn refuse(st: &mut DisplaysState, submitted: &Wishes) {
    forget(&mut st.wishes, submitted);
    // What was dragged since was so among what is taken back.
    st.wishes.seen = None;
}

/// The heads are told. What the user has set stays, and the rest is as it is told.
///
/// When the connector set changed (a hotplug/unplug) nothing stays. Returns whether that
/// discarded anything, for a brief status to the user.
pub fn follow(st: &mut DisplaysState, heads: &[Head]) -> bool {
    st.submitted = None;
    let is_same = same_connector_set(&st.heads, heads);
    let is_dropped = !is_same && is_edited(st);
    // Where one is that is off is not told, so it goes by where it was last among the others.
    let by = shift(&st.heads, heads);
    let mut heads = heads.to_vec();
    for head in heads.iter_mut().filter(|head| !head.enabled) {
        if let Some(was) = st.heads.iter().find(|was| was.name == head.name) {
            (head.x, head.y) = shifted((was.x, was.y), by);
        }
    }
    if is_same {
        settle(&st.heads, &mut st.wishes);
        shift_wishes(&mut st.wishes, by);
        settle(&heads, &mut st.wishes);
    } else {
        st.wishes = Wishes::default();
    }
    // The selected connector is preserved by name.
    let name = st.selected.and_then(|i| st.heads.get(i)).map(|h| &h.name);
    let selected = heads.iter().position(|h| Some(&h.name) == name);
    st.selected = selected.or((!heads.is_empty()).then_some(0));
    st.heads = heads;
    // Any in-flight drag was indexed against the *old* head list, which
    // the new one may reorder or shorten (finding #2).
    st.drag = None;
    is_dropped
}

/// `head` as it is once `edit` is applied.
pub fn applied_to(head: &Head, edit: &HeadEdit) -> Head {
    let mut head = head.clone();
    head.enabled = edit.enabled;
    if !edit.enabled {
        return head;
    }
    if let Some(mode) = edit.mode {
        let is = |m: &&Mode| {
            (m.width, m.height, m.refresh_mhz) == (mode.width, mode.height, mode.refresh_mhz)
        };
        head.current_mode = Some(head.modes.iter().find(is).copied().unwrap_or(Mode {
            width: mode.width,
            height: mode.height,
            refresh_mhz: mode.refresh_mhz,
            preferred: false,
        }));
    }
    (head.x, head.y) = edit.position.unwrap_or((head.x, head.y));
    head.scale = edit.scale.unwrap_or(head.scale);
    head.transform = edit.transform.unwrap_or(head.transform);
    head
}

/// A sensible mode to adopt when a head gains a concrete mode but the edit
/// names none: the head's current mode, else its preferred advertised mode,
/// else the first mode it advertises. `None` only for a head that advertises no
/// modes at all (a headless/nested output, where the compositor picks). Used to
/// give a mode-less head a `ModeRequest` the moment it is enabled or the user
/// picks a refresh, so it becomes placeable on the canvas and those edits
/// actually take effect. (#9, #14)
pub fn default_mode_for(head: &Head) -> Option<ModeRequest> {
    head.current_mode
        .or_else(|| head.modes.iter().find(|m| m.preferred).copied())
        .or_else(|| head.modes.first().copied())
        .map(|m| ModeRequest {
            width: m.width,
            height: m.height,
            refresh_mhz: m.refresh_mhz,
        })
}

/// Whether two head snapshots describe the same set of connectors (same names,
/// order-independent). When this holds across a `HeadsChanged`, the change is a
/// property update on the same monitors (a mode list refresh, an unrelated
/// client's `done`, ...) rather than a hotplug, so the user's pending edits and
/// selection can be carried over instead of reset.
pub fn same_connector_set(a: &[Head], b: &[Head]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut an: Vec<&str> = a.iter().map(|h| h.name.as_str()).collect();
    let mut bn: Vec<&str> = b.iter().map(|h| h.name.as_str()).collect();
    an.sort_unstable();
    bn.sort_unstable();
    an == bn
}

/// Distinct `(w, h)` resolutions a head advertises, largest area first.
pub fn distinct_resolutions(modes: &[Mode]) -> Vec<(i32, i32)> {
    let mut out: Vec<(i32, i32)> = Vec::new();
    for m in modes {
        if !out.contains(&(m.width, m.height)) {
            out.push((m.width, m.height));
        }
    }
    out.sort_by_key(|&(w, h)| std::cmp::Reverse(w as i64 * h as i64));
    out
}

/// Refresh rates (mHz) a head offers at a given resolution, highest first.
pub fn refreshes_for(modes: &[Mode], w: i32, h: i32) -> Vec<i32> {
    let mut out: Vec<i32> = modes
        .iter()
        .filter(|m| m.width == w && m.height == h)
        .map(|m| m.refresh_mhz)
        .collect();
    out.sort_unstable_by(|a, b| b.cmp(a));
    out.dedup();
    out
}

/// What a refresh rate is called. A screen in a window, or over the network, has none of its own.
pub fn format_refresh(mhz: i32) -> String {
    match mhz {
        ..=0 => "Automatic".to_string(),
        _ => format!("{:.2} Hz", f64::from(mhz) / 1000.0),
    }
}

/// The layout rect of `head` as `edit` has it, sized from the edit's mode, else one that it
/// advertises, else a 1920×1080 fallback, so that any monitor is on the canvas.
fn rect_of(head: &Head, edit: &HeadEdit) -> Rect {
    let mode = edit.mode.or_else(|| default_mode_for(head));
    let (w, h) = mode
        .map(|m| (m.width, m.height))
        .filter(|(w, h)| *w != 0 && *h != 0)
        .unwrap_or((1920, 1080));
    let (x, y) = edit.position.unwrap_or((head.x, head.y));
    let scale = edit.scale.unwrap_or(1.0);
    head_rect(w, h, scale, edit.transform.unwrap_or(0), x, y)
}

/// Every head's layout rect for drawing and hit-testing, and whether it is enabled. A disabled
/// monitor stays visible on the canvas and can be re-selected to switch it back on: the caller
/// greys out entries whose flag is `false`, and has room for each of them. (#10)
pub fn all_rects(st: &DisplaysState) -> (Vec<Rect>, Vec<bool>) {
    let edits = edits(st);
    let all = st.heads.iter().zip(&edits);
    let (mut rects, enabled): (Vec<Rect>, Vec<bool>) = all
        .map(|(head, edit)| (rect_of(head, edit), edit.enabled))
        .unzip();
    let on = rects.iter().zip(&enabled).filter(|(_, enabled)| **enabled);
    let mut there: Vec<Rect> = on.map(|(rect, _)| *rect).collect();
    for (rect, _) in rects.iter_mut().zip(&enabled).filter(|(_, on)| !**on) {
        if there.iter().any(|other| rect.is_over(other)) {
            *rect = displays_canvas::nearest_fit(*rect, &there).unwrap_or(*rect);
        }
        there.push(*rect);
    }
    (rects, enabled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pages::displays::fixtures::mode;

    /// A single-mode `Head` named `name`, enabled at the origin — the common
    /// shape this module's `follow`/`same_connector_set` tests want.
    fn head(name: &str) -> Head {
        crate::pages::displays::fixtures::head(name, 1920, 1080, 0, 0, true)
    }

    #[test]
    fn distinct_resolutions_dedups_and_orders_by_area() {
        let modes = [
            mode(1920, 1080, 60000, true),
            mode(1920, 1080, 59940, false),
            mode(3840, 2160, 30000, false),
            mode(1280, 720, 60000, false),
        ];
        let res = distinct_resolutions(&modes);
        assert_eq!(res, vec![(3840, 2160), (1920, 1080), (1280, 720)]);
    }

    #[test]
    fn refreshes_for_filters_by_resolution_highest_first() {
        let modes = [
            mode(1920, 1080, 60000, true),
            mode(1920, 1080, 59940, false),
            mode(1920, 1080, 60000, false),
            mode(3840, 2160, 30000, false),
        ];
        // Only the 1080p refreshes, deduped, highest first.
        assert_eq!(refreshes_for(&modes, 1920, 1080), vec![60000, 59940]);
        assert_eq!(refreshes_for(&modes, 3840, 2160), vec![30000]);
        assert_eq!(refreshes_for(&modes, 800, 600), Vec::<i32>::new());
    }

    #[test]
    fn baseline_edit_mirrors_head() {
        let head = Head {
            name: "DP-1".into(),
            description: "Test".into(),
            enabled: true,
            modes: vec![mode(1920, 1080, 60000, true)],
            current_mode: Some(mode(1920, 1080, 60000, true)),
            x: 10,
            y: 20,
            scale: 1.5,
            transform: 2,
        };
        let e = baseline_edit(&head);
        assert_eq!(e.name, "DP-1");
        assert!(e.enabled);
        assert_eq!(
            e.mode,
            Some(ModeRequest {
                width: 1920,
                height: 1080,
                refresh_mhz: 60000
            })
        );
        assert_eq!(e.position, Some((10, 20)));
        assert_eq!(e.scale, Some(1.5));
        assert_eq!(e.transform, Some(2));
    }

    #[test]
    fn same_connector_set_is_order_independent() {
        let a = [head("DP-1"), head("HDMI-A-1")];
        let b = [head("HDMI-A-1"), head("DP-1")];
        assert!(same_connector_set(&a, &b));
        assert!(!same_connector_set(&a, &[head("DP-1")]));
        assert!(!same_connector_set(&a, &[head("DP-1"), head("DP-2")]));
    }

    /// A page that shows `heads`, with the last one selected.
    fn state_of(heads: Vec<Head>) -> DisplaysState {
        DisplaysState {
            selected: heads.len().checked_sub(1),
            heads,
            ..DisplaysState::new()
        }
    }

    #[test]
    fn what_was_set_stays_when_the_set_is_unchanged() {
        // Two heads with pending, unapplied changes of the second.
        let mut st = state_of(vec![head("DP-1"), head("HDMI-A-1")]);
        place(&mut st, 1, (500, 600));
        st.wish(1).enabled = Some(false);

        // A HeadsChanged for the SAME connectors, but reordered and with a
        // refreshed mode list (a property update, not a hotplug).
        let mut hdmi = head("HDMI-A-1");
        hdmi.modes.push(mode(1280, 720, 60000, false));
        assert!(!follow(&mut st, &[hdmi, head("DP-1")]));
        // Selection followed HDMI-A-1 to its new index 0.
        assert_eq!(st.selected, Some(0));
        let edits = edits(&st);
        assert_eq!(edits[0].name, "HDMI-A-1");
        assert_eq!(edits[0].position, Some((500, 600)));
        assert!(!edits[0].enabled);
    }

    #[test]
    fn a_set_change_resets_and_reports_what_it_dropped() {
        let mut st = state_of(vec![head("DP-1"), head("HDMI-A-1")]);
        place(&mut st, 0, (123, 456));

        // HDMI-A-1 was unplugged: the connector set changed.
        assert!(
            follow(&mut st, &[head("DP-1")]),
            "unapplied edits were discarded"
        );
        assert_eq!(edits(&st), vec![baseline_edit(&head("DP-1"))]);
        // Selection was on the now-gone head, so it resets to the first head.
        assert_eq!(st.selected, Some(0));
    }

    #[test]
    fn untouched_heads_follow_external_changes() {
        // Two heads; the user touched only DP-1. HDMI-A-1 is left untouched.
        let mut hdmi = head("HDMI-A-1");
        hdmi.x = 1920;
        let mut st = state_of(vec![head("DP-1"), hdmi.clone()]);
        place(&mut st, 0, (3840, 0));

        // An *external* actor moved and rescaled HDMI-A-1.
        (hdmi.x, hdmi.y, hdmi.scale) = (2020, 200, 2.0);
        assert!(!follow(&mut st, &[head("DP-1"), hdmi.clone()]));
        // The one that was put on its right still is there.
        assert_eq!(edits(&st)[0].position, Some((2980, 200)));
        // HDMI-A-1 is as it is on, and not as it was. (#11)
        assert_eq!(edits(&st)[1], baseline_edit(&hdmi));
    }

    #[test]
    fn default_mode_for_prefers_current_then_preferred_then_first() {
        // current_mode wins.
        let mut h = head("DP-1");
        h.modes = vec![mode(1920, 1080, 60000, true), mode(1280, 720, 60000, false)];
        h.current_mode = Some(mode(1280, 720, 60000, false));
        assert_eq!(
            default_mode_for(&h),
            Some(ModeRequest {
                width: 1280,
                height: 720,
                refresh_mhz: 60000
            })
        );

        // No current_mode: the preferred advertised mode wins over the first.
        let mut h = head("DP-1");
        h.modes = vec![mode(1280, 720, 60000, false), mode(1920, 1080, 60000, true)];
        h.current_mode = None;
        assert_eq!(
            default_mode_for(&h),
            Some(ModeRequest {
                width: 1920,
                height: 1080,
                refresh_mhz: 60000
            })
        );

        // No current and none preferred: the first advertised mode.
        let mut h = head("DP-1");
        h.modes = vec![
            mode(1600, 900, 60000, false),
            mode(1920, 1080, 60000, false),
        ];
        h.current_mode = None;
        assert_eq!(
            default_mode_for(&h),
            Some(ModeRequest {
                width: 1600,
                height: 900,
                refresh_mhz: 60000
            })
        );

        // A truly mode-less head (headless/nested) yields None.
        let mut h = head("HEADLESS-1");
        h.modes = vec![];
        h.current_mode = None;
        assert_eq!(default_mode_for(&h), None);
    }

    #[test]
    fn all_rects_includes_disabled_heads_for_selection() {
        // A disabled head must still produce a rect so it stays visible and
        // selectable on the canvas. (#10)
        let mut st = state_of(vec![head("DP-1"), head("HDMI-A-1")]);
        st.wish(1).enabled = Some(false);

        let (rects, enabled) = all_rects(&st);
        assert_eq!(rects.len(), 2);
        assert_eq!(enabled, vec![true, false]);
    }

    #[test]
    fn all_rects_sizes_a_mode_less_head_with_a_fallback() {
        // A head with no mode info at all still gets a non-zero placeholder rect
        // so it can be hit-tested and selected.
        let mut h = head("HEADLESS-1");
        h.modes = vec![];
        h.current_mode = None;
        let (rects, _enabled) = all_rects(&state_of(vec![h]));
        assert_eq!(rects.len(), 1);
        assert!(
            rects[0].w > 0.0 && rects[0].h > 0.0,
            "fallback rect must be non-empty"
        );
    }

    #[test]
    fn transform_dropdown_exposes_all_eight_variants() {
        // Every raw wl_output.transform value 0-7 must be selectable and
        // round-trip, so a flipped head (4-7) is neither mislabeled Normal nor
        // silently un-flipped. (#8)
        assert_eq!(TRANSFORM_VALUES.len(), 8);
        assert_eq!(TRANSFORM_LABELS.len(), 8);
        for t in 0..8 {
            let sel = TRANSFORM_VALUES.iter().position(|&v| v == t);
            assert_eq!(
                sel,
                Some(t as usize),
                "transform {t} must be present at its index"
            );
        }
    }

    #[test]
    fn a_set_change_without_pending_edits_drops_nothing() {
        let mut st = state_of(vec![head("DP-1")]);
        // A clean hotplug (no unapplied work) must not claim edits were dropped.
        assert!(!follow(&mut st, &[head("DP-1"), head("DP-2")]));
        assert_eq!(edits(&st).len(), 2);
    }
}

#[cfg(test)]
mod move_proof {
    /// The twelve module tests of the old `pages/displays.rs` now live here,
    /// and every item they exercise is reachable at this path.
    ///
    /// Mutation check: rename `state::follow` to `state::follow2`; this
    /// test stops compiling. Restore.
    #[test]
    fn the_pure_core_is_reachable_at_pages_displays_state() {
        let mut st = super::DisplaysState::new();
        assert!(!super::follow(&mut st, &[]));
        assert!(super::edits(&st).is_empty());
        assert_eq!(st.selected, None);
        assert_eq!(super::CANVAS_MARGIN, 16.0);
        assert_eq!(super::SNAP_THRESHOLD, 40.0);
        assert_eq!(super::TRANSFORM_VALUES, [0, 1, 2, 3, 4, 5, 6, 7]);
    }
}
