//! The Displays page's per-head control panel.
//!
//! The GTK page kept a `refresh_controls` closure that both recomputed the
//! option lists *and* wrote them into six widgets. On an Elm loop the writes
//! disappear: [`repopulate`] keeps only the model half — the two option
//! vectors a dropdown index maps back through — and [`view`] renders them.

use icedtea_ui::layout::Align;
use icedtea_ui::view::View;
use icedtea_ui::view::builders::{
    DropDownExt, GridExt, SpinButtonExt, box_, drop_down, grid, label, spin_button, switch,
};
use icedtea_ui::widgets::types::Orientation;

use crate::app::{Msg, SettingsModel};
use crate::outputs::{Head, HeadEdit, ModeRequest};
use crate::pages::displays::state::{
    self, DisplaysState, TRANSFORM_LABELS, TRANSFORM_VALUES, distinct_resolutions, format_refresh,
    refreshes_for,
};
use crate::pages::displays_canvas::{self, Rect};

/// The scale spinner's bounds and step — the GTK
/// `SpinButton::with_range(0.5, 4.0, 0.25)` with `set_digits(2)`.
pub const SCALE_MIN: f64 = 0.5;
/// See [`SCALE_MIN`].
pub const SCALE_MAX: f64 = 4.0;
/// See [`SCALE_MIN`].
pub const SCALE_STEP: f64 = 0.25;
/// See [`SCALE_MIN`].
pub const SCALE_DIGITS: u32 = 2;

/// The selected head's index, or `None` when there is no live selection.
fn selection(st: &DisplaysState) -> Option<usize> {
    st.selected
        .filter(|&i| i < st.heads.len() && i < st.edits.len())
}

/// Recompute `res_options` / `refresh_options` for the current selection.
///
/// Every `update` arm that changes the selection or an edit calls this, exactly
/// where the GTK page called `refresh_controls`.
pub fn repopulate(st: &mut DisplaysState) {
    let Some(idx) = selection(st) else {
        st.res_options.clear();
        st.refresh_options.clear();
        return;
    };
    let modes = st.heads[idx].modes.clone();
    let edit = st.edits[idx].clone();

    let res_options = distinct_resolutions(&modes);
    let (cur_w, cur_h) = edit.mode.map_or((0, 0), |m| (m.width, m.height));
    let res_sel = res_options
        .iter()
        .position(|&(w, h)| w == cur_w && h == cur_h)
        .unwrap_or(0);
    let (sel_w, sel_h) = res_options.get(res_sel).copied().unwrap_or((cur_w, cur_h));
    let refresh_options = refreshes_for(&modes, sel_w, sel_h);

    st.res_options = res_options;
    st.refresh_options = refresh_options;
}

/// `"{w}x{h}"` per distinct resolution, in `res_options` order.
#[must_use]
pub fn resolution_labels(st: &DisplaysState) -> Vec<String> {
    st.res_options
        .iter()
        .map(|(w, h)| format!("{w}\u{d7}{h}"))
        .collect()
}

/// `"{n:.2} Hz"` per refresh rate, in `refresh_options` order.
#[must_use]
pub fn refresh_labels(st: &DisplaysState) -> Vec<String> {
    st.refresh_options
        .iter()
        .map(|&r| format_refresh(r))
        .collect()
}

/// The resolution dropdown's selected index; `0` when the edit names none.
#[must_use]
pub fn resolution_index(st: &DisplaysState) -> usize {
    let Some(idx) = selection(st) else { return 0 };
    let (w, h) = st.edits[idx].mode.map_or((0, 0), |m| (m.width, m.height));
    st.res_options
        .iter()
        .position(|&(ow, oh)| ow == w && oh == h)
        .unwrap_or(0)
}

/// The refresh dropdown's selected index; `0` when the edit names none.
#[must_use]
pub fn refresh_index(st: &DisplaysState) -> usize {
    let Some(idx) = selection(st) else { return 0 };
    let r = st.edits[idx].mode.map_or(0, |m| m.refresh_mhz);
    st.refresh_options.iter().position(|&o| o == r).unwrap_or(0)
}

/// The transform dropdown's selected index, over all eight raw
/// `wl_output.transform` values (state.rs finding #8).
#[must_use]
pub fn transform_index(st: &DisplaysState) -> usize {
    let Some(idx) = selection(st) else { return 0 };
    let t = st.edits[idx].transform.unwrap_or(0);
    TRANSFORM_VALUES.iter().position(|&v| v == t).unwrap_or(0)
}

/// What the spinner shows of `scale`.
#[must_use]
pub fn reads_as(scale: f64) -> f64 {
    let shown = 10_f64.powi(SCALE_DIGITS as i32);
    (scale * shown).round() / shown
}

/// The scale that is meant by `value` for the head `idx`. The protocol has it in parts of 256.
///
/// One that reads like what is on is that: the spinner does not show all of the digits.
fn scale_of(st: &DisplaysState, idx: usize, value: f64) -> f64 {
    let is = st.heads[idx].scale;
    match reads_as(value) == reads_as(is) {
        true => is,
        false => (value * 256.0).round() / 256.0,
    }
}

/// The scale spinner's value; `1.0` when the edit names none.
///
/// It is what was typed for as long as that is the scale: given anything else, the spinner
/// writes that out over a number that is not typed to its end.
#[must_use]
pub fn scale_value(st: &DisplaysState) -> f64 {
    let Some(idx) = selection(st) else { return 1.0 };
    let scale = st.edits[idx].scale.unwrap_or(1.0);
    let typed = st.typed.filter(|(head, _)| *head == idx);
    let typed = typed.map(|(_, value)| value);
    typed
        .filter(|value| scale_of(st, idx, *value) == scale)
        .unwrap_or_else(|| reads_as(scale))
}

/// `"{x}, {y}"`, or an em dash when nothing is selected.
#[must_use]
pub fn position_text(st: &DisplaysState) -> String {
    match selection(st) {
        Some(idx) => {
            let (x, y) = st.edits[idx].position.unwrap_or((0, 0));
            format!("{x}, {y}")
        }
        None => "\u{2014}".to_string(),
    }
}

/// The per-head panel: enabled, resolution, refresh, scale, transform,
/// position — the same six controls, in the same order, as the GTK grid.
#[must_use]
pub fn view(m: &SettingsModel) -> View<Msg> {
    let st = &m.displays;
    let live = selection(st).is_some();
    let enabled = selection(st).is_some_and(|i| st.edits[i].enabled);

    let res_labels = resolution_labels(st);
    let res_refs: Vec<&str> = res_labels.iter().map(String::as_str).collect();
    let ref_labels = refresh_labels(st);
    let ref_refs: Vec<&str> = ref_labels.iter().map(String::as_str).collect();

    let mut children: Vec<View<Msg>> = Vec::with_capacity(12);
    children.extend(crate::pages::labeled_row(
        0,
        "Enabled",
        switch(enabled)
            .id("displays_enabled")
            .halign(Align::Start)
            .sensitive(live)
            .on_toggle(Msg::HeadEnabledToggled),
    ));
    children.extend(crate::pages::labeled_row(
        1,
        "Resolution",
        drop_down(&res_refs)
            .selected(resolution_index(st))
            .id("displays_resolution")
            .sensitive(live && !res_refs.is_empty())
            .on_selected(Msg::ResolutionSelected),
    ));
    children.extend(crate::pages::labeled_row(
        2,
        "Refresh",
        drop_down(&ref_refs)
            .selected(refresh_index(st))
            .id("displays_refresh")
            .sensitive(live && !ref_refs.is_empty())
            .on_selected(Msg::RefreshSelected),
    ));
    children.extend(crate::pages::labeled_row(
        3,
        "Scale",
        spin_button(scale_value(st), SCALE_MIN, SCALE_MAX)
            .step(SCALE_STEP)
            .digits(SCALE_DIGITS)
            .id("displays_scale")
            .sensitive(live)
            .on_value_changed(Msg::HeadScaleChanged),
    ));
    children.extend(crate::pages::labeled_row(
        4,
        "Transform",
        drop_down(&TRANSFORM_LABELS)
            .selected(transform_index(st))
            .id("displays_transform")
            .sensitive(live)
            .on_selected(Msg::TransformSelected),
    ));
    children.extend(crate::pages::labeled_row(
        5,
        "Position",
        label(&position_text(st))
            .id("displays_position")
            .halign(Align::Start),
    ));

    box_(
        Orientation::Vertical,
        [grid(children).row_spacing(8u32).column_spacing(12u32)],
    )
    .id("displays_controls")
}

/// Toggle the selected head's `enabled` flag.
///
/// Enabling a head whose edit names no mode would leave it unplaceable on the
/// canvas and applied at a mode the user never saw, so it adopts the head's
/// default mode (state.rs finding #9).
pub fn set_enabled(st: &mut DisplaysState, on: bool) {
    let Some(idx) = selection(st) else { return };
    st.edits[idx].enabled = on;
    if on && st.edits[idx].mode.is_none() {
        let default_mode = st.heads.get(idx).and_then(state::default_mode_for);
        if default_mode.is_some() {
            st.edits[idx].mode = default_mode;
        }
    }
    repopulate(st);
}

/// Make a `change` to the size of the head `idx`, and have the others keep to its edges.
fn resize(st: &mut DisplaysState, idx: usize, change: impl FnOnce(&mut HeadEdit)) {
    let before = state::enabled_rects(st);
    let placed = st.placed.take().filter(|placed| placed.0 == before.0);
    let placed = placed.unwrap_or(before);
    change(&mut st.edits[idx]);
    let (heads, now) = state::enabled_rects(st);
    // It had no size before.
    if heads != placed.0 {
        return;
    }
    let places = displays_canvas::arranged(&placed.1, &now);
    for ((head, now), place) in heads.into_iter().zip(now).zip(places) {
        if (now.x, now.y) != (place.x, place.y) {
            st.edits[head].position = Some((place.x.round() as i32, place.y.round() as i32));
        }
    }
    st.placed = Some(placed);
}

/// Take back all of the edits that is as in `refused`, which was applied in vain. What was
/// changed since is not.
///
/// If the user has placed any head since, or switched one and then changed a size, the
/// arrangement is as it was then, and else that of what is on. A head that is not in it goes
/// where it is, or beside the others if one is there now.
pub fn take_back(st: &mut DisplaysState, refused: &[HeadEdit]) {
    let live: Vec<HeadEdit> = st.heads.iter().map(state::baseline_edit).collect();
    let (is, was) = (state::rects_of(&live, &st.heads), state::enabled_rects(st));
    let placed = st.placed.take().unwrap_or_else(|| was.clone());
    let placed = match st.placed_before.take().as_ref() == Some(&placed) {
        true => is.clone(),
        false => placed,
    };
    for ((edit, live), refused) in st.edits.iter_mut().zip(live).zip(refused) {
        state::rebase(edit, refused, live);
    }
    arrange(st, &placed, &is, &was);
}

/// The heads are told, which are the same ones as before. What the user has not changed of each is
/// as it is told, and what they have stays. A place counts only if they put a head there: one
/// that comes of the sizes does so again.
pub fn follow(st: &mut DisplaysState, heads: &[Head], edits: Vec<HeadEdit>) {
    let live = |heads: &[Head]| heads.iter().map(state::baseline_edit).collect::<Vec<_>>();
    // They may be in another order now.
    let to = |head: &usize| {
        let name = &st.heads[*head].name;
        heads.iter().position(|head| head.name == *name)
    };
    let moved = |(old, rects): Places| -> Places {
        let now = old.iter().filter_map(to).zip(rects);
        now.unzip()
    };
    let before = moved(state::rects_of(&live(&st.heads), &st.heads));
    let was = moved(state::enabled_rects(st));
    let placed = st.placed.take().map_or_else(|| was.clone(), moved);
    let is = state::rects_of(&live(heads), heads);
    st.heads = heads.to_vec();
    st.edits = edits;
    let mut own = Places::default();
    for (head, rect) in placed.0.into_iter().zip(placed.1) {
        let is_users = find(&before, head).is_none_or(|was| (was.x, was.y) != (rect.x, rect.y));
        if !is_users {
            st.edits[head].position = Some((heads[head].x, heads[head].y));
        }
        if let Some(rect) = is_users.then_some(rect).or(find(&is, head)) {
            own.0.push(head);
            own.1.push(rect);
        }
    }
    arrange(st, &own, &is, &was);
}

/// Some of the heads, and where each is.
type Places = (Vec<usize>, Vec<Rect>);

fn find((heads, rects): &Places, head: usize) -> Option<Rect> {
    let at = heads.iter().position(|other| *other == head)?;
    Some(rects[at])
}

/// Have the heads as they were `placed`, with the sizes that they have now. One that was not goes
/// where it is, or beside the others if one is there. It may lie over one if it does so in what
/// `is` on, or did in what `was` shown.
fn arrange(st: &mut DisplaysState, placed: &Places, is: &Places, was: &Places) {
    let (heads, rects) = state::enabled_rects(st);
    let now = heads.into_iter().zip(rects);
    let (known, others): (Vec<_>, Vec<_>) =
        now.partition(|(head, _)| find(placed, *head).is_some());
    let before: Vec<Rect> = known.iter().filter_map(|to| find(placed, to.0)).collect();
    let (heads, now): (Vec<usize>, Vec<Rect>) = known.into_iter().unzip();
    let places = displays_canvas::arranged(&before, &now);
    let mut there: Vec<(usize, Rect)> = heads.iter().copied().zip(places).collect();
    st.placed = others.is_empty().then_some((heads, before));
    for (head, rect) in others {
        // The user may have some lie over each other.
        let is_over = |all, other| match (find(all, head), find(all, other)) {
            (Some(one), Some(other)) => one.is_over(&other),
            _ => false,
        };
        let is_free = there
            .iter()
            .all(|(other, to)| !rect.is_over(to) || is_over(is, *other) || is_over(was, *other));
        let all: Vec<Rect> = there.iter().map(|(_, to)| *to).collect();
        let beside = displays_canvas::nearest_fit(rect, &all).filter(|_| !is_free);
        there.push((head, beside.unwrap_or(rect)));
    }
    for (head, place) in there {
        st.edits[head].position = Some((place.x.round() as i32, place.y.round() as i32));
    }
}

/// Pick `index` from the resolution list.
///
/// The current refresh survives when the new resolution offers it; otherwise
/// the resolution's highest is taken.
pub fn pick_resolution(st: &mut DisplaysState, index: usize) {
    let Some(idx) = selection(st) else { return };
    let Some(&(w, h)) = st.res_options.get(index) else {
        return;
    };
    let modes = st.heads[idx].modes.clone();
    let refreshes = refreshes_for(&modes, w, h);
    let cur = st.edits[idx].mode.map(|m| m.refresh_mhz);
    let refresh = cur
        .filter(|r| refreshes.contains(r))
        .or_else(|| refreshes.first().copied())
        .unwrap_or(0);
    resize(st, idx, |edit| {
        edit.mode = Some(ModeRequest {
            width: w,
            height: h,
            refresh_mhz: refresh,
        });
    });
    repopulate(st);
}

/// Pick `index` from the refresh list.
///
/// On a head whose edit names no mode the refresh list was built for the first
/// resolution, so a whole mode is synthesized from it — otherwise the pick
/// would be dropped for want of an existing mode (state.rs finding #14).
pub fn pick_refresh(st: &mut DisplaysState, index: usize) {
    let Some(idx) = selection(st) else { return };
    let Some(&r) = st.refresh_options.get(index) else {
        return;
    };
    if let Some(mode) = st.edits[idx].mode.as_mut() {
        mode.refresh_mhz = r;
    } else if let Some(&(w, h)) = st.res_options.first() {
        st.edits[idx].mode = Some(ModeRequest {
            width: w,
            height: h,
            refresh_mhz: r,
        });
    }
    repopulate(st);
}

/// Pick `index` from the transform list, writing the raw `wl_output.transform`
/// value it names. An index past the end falls back to `Normal`.
pub fn pick_transform(st: &mut DisplaysState, index: usize) {
    let Some(idx) = selection(st) else { return };
    let transform = TRANSFORM_VALUES.get(index).copied().unwrap_or(0);
    resize(st, idx, |edit| edit.transform = Some(transform));
}

/// Set the selected head's scale: see [`scale_of`].
pub fn set_scale(st: &mut DisplaysState, value: f64) {
    let Some(idx) = selection(st) else { return };
    let scale = scale_of(st, idx, value);
    st.typed = Some((idx, value));
    resize(st, idx, |edit| edit.scale = Some(scale));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outputs::ModeRequest;
    use crate::pages::displays::fixtures::{head_with_modes, mode};
    use crate::pages::displays::state::{DisplaysState, baseline_edit};

    /// A head advertising 1920x1080@60/144 and 1280x720@60.
    fn multi_mode_head() -> Head {
        head_with_modes(
            "DP-1",
            vec![
                mode(1920, 1080, 60_000, true),
                mode(1920, 1080, 144_000, false),
                mode(1280, 720, 60_000, false),
            ],
            0,
            0,
            true,
        )
    }

    fn state_with(head: Head) -> DisplaysState {
        let mut st = DisplaysState::new();
        st.edits = vec![baseline_edit(&head)];
        st.heads = vec![head];
        st.selected = Some(0);
        repopulate(&mut st);
        st
    }

    /// Mutation check: have `repopulate` build `refresh_options` from the
    /// head's *whole* mode list instead of `refreshes_for` at the selected
    /// resolution; 1280x720's 60 Hz reappears and the length assertion fails.
    /// Restore.
    #[test]
    fn repopulate_fills_the_option_lists_for_the_selected_head() {
        let st = state_with(multi_mode_head());
        assert_eq!(st.res_options, vec![(1920, 1080), (1280, 720)]);
        assert_eq!(st.refresh_options, vec![144_000, 60_000]);
        assert_eq!(
            resolution_labels(&st),
            vec!["1920\u{d7}1080", "1280\u{d7}720"]
        );
        assert_eq!(refresh_labels(&st), vec!["144.00 Hz", "60.00 Hz"]);
    }

    /// Mutation check: have `resolution_index` return `0` unconditionally;
    /// the 1280x720 assertion fails. Restore.
    #[test]
    fn the_dropdown_indices_follow_the_edit() {
        let mut st = state_with(multi_mode_head());
        assert_eq!(resolution_index(&st), 0);
        assert_eq!(refresh_index(&st), 1, "60 Hz is second, 144 Hz first");
        assert_eq!(transform_index(&st), 0);

        st.edits[0].mode = Some(ModeRequest {
            width: 1280,
            height: 720,
            refresh_mhz: 60_000,
        });
        st.edits[0].transform = Some(6);
        repopulate(&mut st);
        assert_eq!(resolution_index(&st), 1);
        assert_eq!(refresh_index(&st), 0, "720p offers only 60 Hz");
        assert_eq!(
            transform_index(&st),
            6,
            "Flipped 180 is TRANSFORM_VALUES[6]"
        );
    }

    /// Mutation check: return `"—"` from `position_text` unconditionally; this
    /// fails on the selected case. Restore.
    #[test]
    fn the_position_text_is_the_edits_position_or_an_em_dash() {
        let mut st = state_with(multi_mode_head());
        assert_eq!(position_text(&st), "0, 0");
        st.edits[0].position = Some((1920, -180));
        assert_eq!(position_text(&st), "1920, -180");
        st.selected = None;
        repopulate(&mut st);
        assert_eq!(position_text(&st), "\u{2014}");
    }

    /// With nothing selected every list empties and the scale falls back to 1.
    ///
    /// Mutation check: drop the `_ =>` arm of `repopulate`; the stale option
    /// lists survive and this fails. Restore.
    #[test]
    fn no_selection_clears_the_option_lists() {
        let mut st = state_with(multi_mode_head());
        st.selected = None;
        repopulate(&mut st);
        assert!(st.res_options.is_empty());
        assert!(st.refresh_options.is_empty());
        assert_eq!(scale_value(&st), 1.0);
    }

    /// A selection index past the end of `heads` is treated as no selection —
    /// never an out-of-bounds index.
    ///
    /// Mutation check: index `st.heads[idx]` directly; this panics. Restore.
    #[test]
    fn a_stale_selection_index_is_treated_as_no_selection() {
        let mut st = state_with(multi_mode_head());
        st.selected = Some(7);
        repopulate(&mut st);
        assert!(st.res_options.is_empty());
        assert_eq!(position_text(&st), "\u{2014}");
    }

    /// Mutation check: drop the `.id("displays_transform")` from `view`; the
    /// id assertion fails. Restore.
    /// Collect every `id` set anywhere in a `View` tree. `icedtea_ui` exposes
    /// no `ids_of` (reconciliation, contract §4.4's id is `PropName::Id` on
    /// `Props`, and `View`'s `children` is a plain public field) — this walks
    /// the raw, unbuilt tree `view` returns directly.
    fn view_ids(v: &icedtea_ui::view::View<crate::app::Msg>) -> Vec<String> {
        fn walk(v: &icedtea_ui::view::View<crate::app::Msg>, out: &mut Vec<String>) {
            if let Some(id) = v.props.str(icedtea_ui::view::PropName::Id) {
                out.push(id.to_string());
            }
            for child in &v.children {
                walk(child, out);
            }
        }
        let mut out = Vec::new();
        walk(v, &mut out);
        out
    }

    #[test]
    fn the_control_panel_ids_are_the_contract_ids() {
        let (m, _workers) = crate::app::tests::test_model();
        let ids = view_ids(&view(&m));
        for id in [
            "displays_enabled",
            "displays_resolution",
            "displays_refresh",
            "displays_scale",
            "displays_transform",
            "displays_position",
        ] {
            assert!(
                ids.iter().any(|got| got == id),
                "missing id {id}; got {ids:?}"
            );
        }
    }

    /// A head that advertises modes but whose edit names none — the state a
    /// disabled head arrives in.
    fn mode_less_head() -> Head {
        let mut head = multi_mode_head();
        head.enabled = false;
        head.current_mode = None;
        head
    }

    /// Contract §2.8 / state.rs finding #9.
    ///
    /// Mutation check: delete the `default_mode_for` call from `set_enabled`;
    /// the mode stays `None` and this fails. Also covers the trailing
    /// `repopulate` call: the lists are cleared beforehand, so deleting that
    /// call leaves `res_options`/`refresh_options` empty and this fails.
    /// Restore.
    #[test]
    fn enabling_a_mode_less_head_gives_it_a_default_mode() {
        let mut st = state_with(mode_less_head());
        st.edits[0].mode = None;
        st.edits[0].enabled = false;
        repopulate(&mut st);
        // Wipe the option lists so only `set_enabled`'s own `repopulate` call
        // can refill them.
        st.res_options.clear();
        st.refresh_options.clear();

        set_enabled(&mut st, true);
        assert!(st.edits[0].enabled);
        assert_eq!(
            st.edits[0].mode,
            Some(ModeRequest {
                width: 1920,
                height: 1080,
                refresh_mhz: 60_000,
            }),
            "the preferred advertised mode is adopted so the head is placeable"
        );
        assert!(state::is_edited(&st));
        assert_eq!(
            st.res_options,
            vec![(1920, 1080), (1280, 720)],
            "the option lists repopulate"
        );
        assert_eq!(st.refresh_options, vec![144_000, 60_000]);
    }

    /// Mutation check: have `pick_resolution` always take `refreshes.first()`;
    /// the retained-144 assertion fails. Also covers the trailing
    /// `repopulate` call: deleting it leaves `refresh_options` at the stale
    /// 1920x1080 list instead of the re-derived 1280x720 one, and the final
    /// assertion fails. Restore.
    #[test]
    fn picking_a_resolution_keeps_the_refresh_when_it_is_offered() {
        let mut st = state_with(multi_mode_head());
        st.edits[0].mode = Some(ModeRequest {
            width: 1920,
            height: 1080,
            refresh_mhz: 144_000,
        });
        repopulate(&mut st);
        // Re-pick 1920x1080: 144 Hz is still offered, so it survives.
        pick_resolution(&mut st, 0);
        assert_eq!(st.edits[0].mode.map(|m| m.refresh_mhz), Some(144_000));
        // Pick 1280x720, which offers only 60 Hz: the highest is taken.
        pick_resolution(&mut st, 1);
        assert_eq!(
            st.edits[0].mode,
            Some(ModeRequest {
                width: 1280,
                height: 720,
                refresh_mhz: 60_000,
            })
        );
        assert!(state::is_edited(&st));
        assert_eq!(
            st.refresh_options,
            vec![60_000],
            "the refresh list re-derives for the newly picked resolution"
        );
    }

    /// state.rs finding #14: a refresh pick on a mode-less head synthesizes a
    /// whole mode from the first resolution rather than being dropped.
    ///
    /// Mutation check: delete the `else if` branch of `pick_refresh`; the mode
    /// stays `None` and this fails. Also covers the trailing `repopulate`
    /// call: the option lists are forced to look like only 1280x720 was ever
    /// offered before the pick, so only `pick_refresh`'s own `repopulate` call
    /// can restore the full, correct list afterward — deleting that call
    /// leaves the forced, incomplete list in place and the final assertion
    /// fails. Restore.
    #[test]
    fn picking_a_refresh_on_a_mode_less_head_synthesizes_a_mode() {
        let mut st = state_with(mode_less_head());
        st.edits[0].mode = None;
        repopulate(&mut st);
        // With no mode the refresh list is built for the first resolution;
        // force that resolution to 1280x720 so the eventual synthesized mode
        // (and the repopulated lists) are distinguishable from what was
        // already sitting in `st` before this call.
        st.res_options = vec![(1280, 720)];
        st.refresh_options = vec![60_000];

        pick_refresh(&mut st, 0);
        assert_eq!(
            st.edits[0].mode,
            Some(ModeRequest {
                width: 1280,
                height: 720,
                refresh_mhz: 60_000,
            })
        );
        assert!(
            !state::is_edited(&st),
            "it is off yet, and there is nothing to apply"
        );
        assert_eq!(
            st.res_options,
            vec![(1920, 1080), (1280, 720)],
            "the option lists repopulate for the synthesized mode, replacing \
             the forced, incomplete list"
        );
        assert_eq!(st.refresh_options, vec![60_000]);
    }

    /// An out-of-range pick, with a valid head selected, is a safe no-op —
    /// never a panic, and nothing in the state moves.
    ///
    /// Mutation check: drop the `st.res_options.get(index)`/
    /// `st.refresh_options.get(index)` bounds guard from `pick_resolution`/
    /// `pick_refresh`; this panics on the out-of-bounds index. Restore.
    #[test]
    fn picking_an_out_of_range_resolution_or_refresh_is_a_no_op() {
        let mut st = state_with(multi_mode_head());
        let before_edit = st.edits[0].clone();
        let before_res = st.res_options.clone();
        let before_refresh = st.refresh_options.clone();

        pick_resolution(&mut st, 99);
        pick_refresh(&mut st, 99);

        assert_eq!(st.edits[0], before_edit, "the edit is untouched");
        assert!(!state::is_edited(&st), "an ignored pick is not an edit");
        assert_eq!(st.res_options, before_res);
        assert_eq!(st.refresh_options, before_refresh);
    }

    /// Mutation check: have `pick_transform` write the *index* instead of
    /// `TRANSFORM_VALUES[index]`; index 6 happens to equal value 6, so use
    /// the out-of-range case below to catch it — an index past the end must
    /// fall back to 0, not write 9. Restore.
    #[test]
    fn picking_a_transform_writes_a_raw_wl_output_value() {
        let mut st = state_with(multi_mode_head());
        pick_transform(&mut st, 5);
        assert_eq!(st.edits[0].transform, Some(TRANSFORM_VALUES[5]));
        pick_transform(&mut st, 9);
        assert_eq!(st.edits[0].transform, Some(0), "out of range falls back");
    }

    /// Each of the controls that give an output another size. One that is off has no place among
    /// the others, neither the one that is changed nor another.
    // Mutation checks: have either control set its value alone; go by all heads.
    #[test]
    fn the_neighbours_go_along_with_each_control() {
        type Change = fn(&mut DisplaysState);
        let changes: [(Change, i32); 3] = [
            (|st| set_scale(st, 2.0), 960),
            (|st| pick_resolution(st, 1), 1280),
            (|st| pick_transform(st, 1), 1080),
        ];
        for (change, edge) in changes {
            for off in [None, Some(0), Some(1)] {
                let mut st = state_with(multi_mode_head());
                for x in [1920, 3840] {
                    let mode = vec![mode(1920, 1080, 60_000, true)];
                    let head = head_with_modes("DP-2", mode, x, 0, true);
                    st.edits.push(baseline_edit(&head));
                    st.heads.push(head);
                }
                if let Some(off) = off {
                    st.edits[off].enabled = false;
                }
                change(&mut st);
                let places: Vec<_> = st.edits.iter().filter_map(|edit| edit.position).collect();
                let expected = match off {
                    None => [(0, 0), (edge, 0), (edge + 1920, 0)],
                    Some(0) => [(0, 0), (1920, 0), (3840, 0)],
                    // The last one is next to none.
                    _ => [(0, 0), (1920, 0), (3840, 0)],
                };
                assert_eq!(places, expected, "{off:?}");
            }
        }
    }

    /// Mutation check: do not write it; this fails.
    #[test]
    fn setting_a_scale_writes_it_and_dirties_the_page() {
        let mut st = state_with(multi_mode_head());
        set_scale(&mut st, 1.75);
        assert_eq!(st.edits[0].scale, Some(1.75));
        assert!(state::is_edited(&st));
    }

    /// Every mutator with nothing selected is a no-op, never a panic.
    ///
    /// Mutation check: drop any `let Some(idx) = selection(st) else` guard;
    /// this panics. Restore.
    #[test]
    fn every_control_mutator_is_a_no_op_with_no_selection() {
        let mut st = state_with(multi_mode_head());
        st.selected = None;
        repopulate(&mut st);
        set_enabled(&mut st, true);
        pick_resolution(&mut st, 0);
        pick_refresh(&mut st, 0);
        pick_transform(&mut st, 3);
        set_scale(&mut st, 2.0);
        assert!(
            !state::is_edited(&st),
            "nothing selected means nothing edited"
        );
    }
}
