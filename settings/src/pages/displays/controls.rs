//! The Displays page's per-head control panel.
//!
//! The GTK page kept a `refresh_controls` closure that both recomputed the
//! option lists *and* wrote them into six widgets. On an Elm loop the writes
//! disappear: [`repopulate`] keeps only the model half — the two option
//! vectors a dropdown index maps back through — and [`view`] renders them.

use icedtea_ui::layout::Align;
use icedtea_ui::view::View;
use icedtea_ui::view::builders::{
    BoxExt, DropDownExt, GridExt, SpinButtonExt, box_, drop_down, grid, label, spin_button, switch,
};
use icedtea_ui::widgets::types::Orientation;

use crate::app::{Msg, SettingsModel};
use crate::outputs::{Head, HeadEdit, ModeRequest};
use crate::pages::displays::state::{
    self, DisplaysState, TRANSFORM_LABELS, TRANSFORM_VALUES, distinct_resolutions, format_refresh,
    refreshes_for,
};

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
    st.selected.filter(|&i| i < st.heads.len())
}

/// What the page shows of the selected head.
fn shown(st: &DisplaysState) -> Option<HeadEdit> {
    selection(st).map(|idx| state::edits(st).swap_remove(idx))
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
    let mode = state::edits(st)[idx].mode;

    let res_options = distinct_resolutions(&modes);
    let (cur_w, cur_h) = mode.map_or((0, 0), |m| (m.width, m.height));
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
    let Some(edit) = shown(st) else { return 0 };
    let (w, h) = edit.mode.map_or((0, 0), |m| (m.width, m.height));
    st.res_options
        .iter()
        .position(|&(ow, oh)| ow == w && oh == h)
        .unwrap_or(0)
}

/// The refresh dropdown's selected index; `0` when the edit names none.
#[must_use]
pub fn refresh_index(st: &DisplaysState) -> usize {
    let Some(edit) = shown(st) else { return 0 };
    let r = edit.mode.map_or(0, |m| m.refresh_mhz);
    st.refresh_options.iter().position(|&o| o == r).unwrap_or(0)
}

/// The transform dropdown's selected index, over all eight raw
/// `wl_output.transform` values (state.rs finding #8).
#[must_use]
pub fn transform_index(st: &DisplaysState) -> usize {
    let Some(edit) = shown(st) else { return 0 };
    let t = edit.transform.unwrap_or(0);
    TRANSFORM_VALUES.iter().position(|&v| v == t).unwrap_or(0)
}

/// What the spinner shows of `scale`.
#[must_use]
pub fn reads_as(scale: f64) -> f64 {
    let shown = 10_f64.powi(SCALE_DIGITS as i32);
    (scale * shown).round() / shown
}

/// The scale that is meant by `value` for `head`. The protocol has it in parts of 256.
///
/// One that reads like what is on is that: the spinner does not show all of the digits.
#[must_use]
pub fn scale_of(head: &Head, value: f64) -> f64 {
    match reads_as(value) == reads_as(head.scale) {
        true => head.scale,
        false => (value * 256.0).round() / 256.0,
    }
}

/// The scale spinner's value; `1.0` with no selection.
///
/// It is what was typed for as long as that is not applied: given anything else, the spinner
/// writes that out over a number that is not typed to its end.
#[must_use]
pub fn scale_value(st: &DisplaysState) -> f64 {
    let Some(idx) = selection(st) else { return 1.0 };
    let head = &st.heads[idx];
    let typed = st.wishes.heads.get(&head.name).and_then(|wish| wish.scale);
    typed.unwrap_or_else(|| reads_as(head.scale))
}

/// `"{x}, {y}"`, or an em dash when nothing is selected, or what is off and so is nowhere: it
/// is drawn where there is room. It counts from 0,0 like the compositor does once it is applied.
#[must_use]
pub fn position_text(st: &DisplaysState) -> String {
    match st
        .selected
        .and_then(|i| state::request(st).into_iter().nth(i))
    {
        Some(edit) if edit.enabled => {
            let (x, y) = edit.position.unwrap_or((0, 0));
            format!("{x}, {y}")
        }
        _ => "\u{2014}".to_string(),
    }
}

/// The per-head panel: enabled, resolution, refresh, scale, transform,
/// position — the same six controls, in the same order, as the GTK grid.
#[must_use]
pub fn view(m: &SettingsModel) -> View<Msg> {
    let st = &m.displays;
    let live = selection(st).is_some();
    let enabled = shown(st).is_some_and(|edit| edit.enabled);
    let is_last = is_last_on(st);

    let res_labels = resolution_labels(st);
    let res_refs: Vec<&str> = res_labels.iter().map(String::as_str).collect();
    let ref_labels = refresh_labels(st);
    let ref_refs: Vec<&str> = ref_labels.iter().map(String::as_str).collect();

    let mut children: Vec<View<Msg>> = Vec::with_capacity(12);
    children.extend(crate::pages::labeled_row(
        0,
        "Enabled",
        box_(
            Orientation::Horizontal,
            [
                switch(enabled)
                    .id("displays_enabled")
                    .sensitive(live && !is_last)
                    .on_toggle(Msg::HeadEnabledToggled),
                label(if is_last { "One display stays on" } else { "" })
                    .id("displays_enabled_why")
                    .valign(Align::Center),
            ],
        )
        .spacing(8)
        .halign(Align::Start),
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

/// Whether the selected head is the only one that is on. The compositor would not switch that off.
fn is_last_on(st: &DisplaysState) -> bool {
    let edits = state::edits(st);
    let is_on = |idx: usize| edits[idx].enabled;
    selection(st).is_some_and(is_on) && edits.iter().filter(|edit| edit.enabled).count() == 1
}

/// Toggle the selected head's `enabled` flag, unless none would be left on.
pub fn set_enabled(st: &mut DisplaysState, on: bool) {
    let Some(idx) = selection(st) else { return };
    if !on && is_last_on(st) {
        return;
    }
    st.wish(idx).enabled = Some(on);
    repopulate(st);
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
    let refreshes = refreshes_for(&st.heads[idx].modes, w, h);
    let cur = state::edits(st)[idx].mode.map(|m| m.refresh_mhz);
    let refresh = cur
        .filter(|r| refreshes.contains(r))
        .or_else(|| refreshes.first().copied())
        .unwrap_or(0);
    st.wish(idx).mode = Some(ModeRequest {
        width: w,
        height: h,
        refresh_mhz: refresh,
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
    let size = state::edits(st)[idx].mode.map(|m| (m.width, m.height));
    if let Some((width, height)) = size.or(st.res_options.first().copied()) {
        st.wish(idx).mode = Some(ModeRequest {
            width,
            height,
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
    st.wish(idx).transform = Some(transform);
}

/// Set the selected head's scale: see [`scale_of`].
pub fn set_scale(st: &mut DisplaysState, value: f64) {
    let Some(idx) = selection(st) else { return };
    st.wish(idx).scale = Some(value);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outputs::ModeRequest;
    use crate::pages::displays::fixtures::{head_with_modes, mode};
    use crate::pages::displays::state::DisplaysState;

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

        st.wish(0).mode = Some(ModeRequest {
            width: 1280,
            height: 720,
            refresh_mhz: 60_000,
        });
        st.wish(0).transform = Some(6);
        repopulate(&mut st);
        assert_eq!(resolution_index(&st), 1);
        assert_eq!(refresh_index(&st), 0, "720p offers only 60 Hz");
        assert_eq!(
            transform_index(&st),
            6,
            "Flipped 180 is TRANSFORM_VALUES[6]"
        );
    }

    /// Mutation checks: return `"—"` from `position_text` unconditionally; take the edit
    /// instead of the request.
    #[test]
    fn the_position_text_is_the_edits_position_or_an_em_dash() {
        let mut st = state_with(multi_mode_head());
        let mut other = st.heads[0].clone();
        other.name = "another".to_owned();
        other.x = -5000;
        st.heads.push(other);
        assert_eq!(position_text(&st), "5000, 0");
        state::place(&mut st, 0, (-7000, -180));
        assert_eq!(position_text(&st), "0, 0");
        state::place(&mut st, 0, (-3080, -180));
        assert_eq!(position_text(&st), "1920, 0");
        set_enabled(&mut st, false);
        assert_eq!(position_text(&st), "\u{2014}");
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

    /// A head that advertises modes and has none — the state a disabled head
    /// arrives in.
    fn mode_less_head() -> Head {
        let mut head = multi_mode_head();
        head.enabled = false;
        head.current_mode = None;
        head
    }

    /// Contract §2.8 / state.rs finding #9.
    ///
    /// Mutation check: delete the `default_mode_for` call from `state::sized`;
    /// the mode stays `None` and this fails. Also covers the trailing
    /// `repopulate` call: the lists are cleared beforehand, so deleting that
    /// call leaves `res_options`/`refresh_options` empty and this fails.
    /// Restore.
    #[test]
    fn enabling_a_mode_less_head_gives_it_a_default_mode() {
        let mut st = state_with(mode_less_head());
        repopulate(&mut st);
        // Wipe the option lists so only `set_enabled`'s own `repopulate` call
        // can refill them.
        st.res_options.clear();
        st.refresh_options.clear();

        set_enabled(&mut st, true);
        assert!(state::edits(&st)[0].enabled);
        assert_eq!(
            state::edits(&st)[0].mode,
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

    /// One that is on and has none of its modes keeps what it has.
    // Mutation check: give each head without a mode the default one.
    #[test]
    fn only_a_head_that_is_switched_on_gets_a_mode() {
        let mut head = multi_mode_head();
        head.current_mode = None;
        let mut st = state_with(head);
        set_scale(&mut st, 2.0);
        assert_eq!(state::edits(&st)[0].mode, None);
    }

    /// Mutation check: have `pick_resolution` always take `refreshes.first()`;
    /// the retained-144 assertion fails. Also covers the trailing
    /// `repopulate` call: deleting it leaves `refresh_options` at the stale
    /// 1920x1080 list instead of the re-derived 1280x720 one, and the final
    /// assertion fails. Restore.
    #[test]
    fn picking_a_resolution_keeps_the_refresh_when_it_is_offered() {
        let mut st = state_with(multi_mode_head());
        st.wish(0).mode = Some(ModeRequest {
            width: 1920,
            height: 1080,
            refresh_mhz: 144_000,
        });
        repopulate(&mut st);
        // Re-pick 1920x1080: 144 Hz is still offered, so it survives.
        pick_resolution(&mut st, 0);
        assert_eq!(
            state::edits(&st)[0].mode.map(|m| m.refresh_mhz),
            Some(144_000)
        );
        // Pick 1280x720, which offers only 60 Hz: the highest is taken.
        pick_resolution(&mut st, 1);
        assert_eq!(
            state::edits(&st)[0].mode,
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
    /// Mutation check: take only the mode's own size in `pick_refresh`; the mode
    /// stays `None` and this fails. Also covers the trailing `repopulate`
    /// call: the option lists are forced to look like only 1280x720 was ever
    /// offered before the pick, so only `pick_refresh`'s own `repopulate` call
    /// can restore the full, correct list afterward — deleting that call
    /// leaves the forced, incomplete list in place and the final assertion
    /// fails. Restore.
    #[test]
    fn picking_a_refresh_on_a_mode_less_head_synthesizes_a_mode() {
        let mut st = state_with(mode_less_head());
        repopulate(&mut st);
        // With no mode the refresh list is built for the first resolution;
        // force that resolution to 1280x720 so the eventual synthesized mode
        // (and the repopulated lists) are distinguishable from what was
        // already sitting in `st` before this call.
        st.res_options = vec![(1280, 720)];
        st.refresh_options = vec![60_000];

        pick_refresh(&mut st, 0);
        assert_eq!(
            state::edits(&st)[0].mode,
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
        let before_edit = state::edits(&st);
        let before_res = st.res_options.clone();
        let before_refresh = st.refresh_options.clone();

        pick_resolution(&mut st, 99);
        pick_refresh(&mut st, 99);

        assert_eq!(state::edits(&st), before_edit, "the edit is untouched");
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
        assert_eq!(state::edits(&st)[0].transform, Some(TRANSFORM_VALUES[5]));
        pick_transform(&mut st, 9);
        assert_eq!(
            state::edits(&st)[0].transform,
            Some(0),
            "out of range falls back"
        );
    }

    /// Each of the controls that give an output another size. One that is off has no place among
    /// the others, neither the one that is changed nor another.
    // Mutation checks: have the neighbours stay; give one that is off its size.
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
                for (name, x) in [("DP-2", 1920), ("DP-3", 3840)] {
                    let mode = vec![mode(1920, 1080, 60_000, true)];
                    let head = head_with_modes(name, mode, x, 0, true);
                    st.heads.push(head);
                }
                if let Some(off) = off {
                    st.wish(off).enabled = Some(false);
                }
                change(&mut st);
                let places: Vec<_> = state::edits(&st)
                    .iter()
                    .filter_map(|edit| edit.position)
                    .collect();
                let expected = match off {
                    None => [(0, 0), (edge, 0), (edge + 1920, 0)],
                    Some(0) => [(0, 0), (1920, 0), (3840, 0)],
                    // The one that is off keeps its place, and leaves no gap.
                    _ => [(0, 0), (edge, 0), (edge, 0)],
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
        assert_eq!(state::edits(&st)[0].scale, Some(1.75));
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
