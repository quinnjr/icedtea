//! The Displays page: a visual drag canvas of the connected monitors plus
//! per-monitor controls (enabled / resolution / refresh / scale / transform),
//! talking to the running compositor over `zwlr_output_management_v1` via the
//! GTK-free [`crate::outputs`] client.
//!
//! Unlike the other pages this one does **not** go through the redb `Config`
//! working-copy — the compositor persists applied layouts on its side. Edits
//! accumulate into a per-head [`crate::outputs::HeadEdit`] set; **Test** and
//! **Apply** ship that set down the protocol, and results (or a lost
//! connection) come back on the toolkit's `App::on_fd` pump.

pub mod canvas;
pub mod controls;
pub mod state;

/// Shared `Head`/`Mode` test fixtures for this page's submodules.
///
/// The four test modules under `pages::displays` (`mod`, `canvas`, `state`,
/// `controls`) used to each carry their own `head`/`mode` builders with
/// drifting signatures; this is the single home they now share.
#[cfg(test)]
pub(crate) mod fixtures {
    use crate::outputs::{Head, Mode};

    /// A `Mode` with the given geometry.
    #[must_use]
    pub(crate) fn mode(w: i32, h: i32, refresh_mhz: i32, preferred: bool) -> Mode {
        Mode {
            width: w,
            height: h,
            refresh_mhz,
            preferred,
        }
    }

    /// A `Head` advertising exactly `modes` (its `current_mode` is the first),
    /// named `name`, positioned at (`x`, `y`), scale 1.0, transform 0.
    #[must_use]
    pub(crate) fn head_with_modes(
        name: &str,
        modes: Vec<Mode>,
        x: i32,
        y: i32,
        enabled: bool,
    ) -> Head {
        let current_mode = modes.first().copied();
        Head {
            name: name.to_string(),
            description: format!("{name} display"),
            enabled,
            modes,
            current_mode,
            x,
            y,
            scale: 1.0,
            transform: 0,
        }
    }

    /// A single-mode `Head`: `w`x`h`@60Hz (preferred) at (`x`, `y`).
    #[must_use]
    pub(crate) fn head(name: &str, w: i32, h: i32, x: i32, y: i32, enabled: bool) -> Head {
        head_with_modes(name, vec![mode(w, h, 60_000, true)], x, y, enabled)
    }
}

use icedtea_ui::layout::Align;
use icedtea_ui::view::View;
use icedtea_ui::view::builders::{BoxExt, box_, button, label};
use icedtea_ui::widgets::types::Orientation;

use crate::app::{Msg, SettingsModel};
use crate::outputs::{HeadEdit, OutputsMsg};
use crate::pages::displays::state::DisplaysState;

/// The whole Displays page.
///
/// Either the "output management unavailable" explanation, or the canvas, the
/// per-head panel and the page's own footer — the GTK page's `unavailable`
/// label / `content` box pair, now a branch instead of two visibility flags.
#[must_use]
pub fn view(m: &SettingsModel) -> View<Msg> {
    if !m.outputs_available {
        return box_(
            Orientation::Vertical,
            [label(UNAVAILABLE_TEXT)
                .id("displays_unavailable")
                .halign(Align::Center)
                .valign(Align::Center)],
        )
        .id("displays");
    }
    box_(
        Orientation::Vertical,
        [
            box_(
                Orientation::Horizontal,
                [canvas::view(m), controls::view(m)],
            )
            .spacing(12u32)
            .id("displays_content"),
            footer(m),
        ],
    )
    .spacing(8u32)
    .margin(12, 12, 12, 12)
    .id("displays")
}

/// Shown instead of the page when there is no compositor to talk to.
pub const UNAVAILABLE_TEXT: &str =
    "output management unavailable \u{2014} is the icedtea compositor running?";
/// A hotplug discarded unapplied edits.
pub const STATUS_DROPPED: &str = "Displays changed \u{2014} pending edits discarded";
/// A preview was accepted.
pub const STATUS_TEST_OK: &str = "Test succeeded";
/// A preview was rejected.
pub const STATUS_TEST_REJECTED: &str = "Test rejected by the compositor";
/// A real apply landed.
pub const STATUS_APPLIED: &str = "Applied";
/// A real apply was rejected.
pub const STATUS_REJECTED: &str = "Configuration rejected by the compositor";
/// The compositor superseded the request.
pub const STATUS_SUPERSEDED: &str = "Configuration superseded \u{2014} re-reading";
/// A preview is in flight.
pub const STATUS_TESTING: &str = "Testing\u{2026}";
/// A real apply is in flight.
pub const STATUS_APPLYING: &str = "Applying\u{2026}";
/// Shown in place of an empty `displays_status`: nothing has happened yet,
/// but the label must still say something.
///
/// The page keeps an empty status label out of the tree on purpose: idle
/// reads as "Ready" rather than blank. The original reason — that `hexpand`
/// was inert for a plain `Container::Box` child, so an empty label measured
/// zero-width and never painted — no longer holds, since the alignment and
/// expansion props are honored on plain children now. The product choice
/// stands on its own: an empty label paints no glyphs whatever width it is
/// given, and "Ready" is the honest idle status anyway.
pub const STATUS_READY: &str = "Ready";

/// Reset the pending edits back to the last-known head snapshot, or to the Apply that is
/// under way.
pub fn reset_edits(st: &mut DisplaysState) {
    st.edits = state::applied_edits(st);
    st.placed = st.submitted.as_ref().and(st.placed_before.clone());
    if st.selected.is_none_or(|i| i >= st.heads.len()) {
        st.selected = if st.heads.is_empty() { None } else { Some(0) };
    }
}

/// Recompute and publish the canvas view for the current edits.
///
/// The GTK page did this from inside the draw callback; an Elm paint callback
/// may not touch the model (plan P4-D3), so `update` republishes it whenever
/// the head set changes, using the same fixed canvas size the paint uses.
pub fn republish_view(st: &mut DisplaysState) {
    let (_idxs, rects, _enabled) = state::all_rects(st);
    st.view = crate::pages::displays_canvas::compute_view(
        &rects,
        canvas::CANVAS_W,
        canvas::CANVAS_H,
        state::CANVAS_MARGIN,
    );
}

/// Clear an outstanding Test/Apply latch. Returns what was to be applied.
fn end_request(m: &mut SettingsModel) -> Option<Vec<HeadEdit>> {
    m.displays_in_flight = false;
    m.displays.submitted.take()
}

/// Latch a Test/Apply of the current edits, which was sent.
fn begin_request(m: &mut SettingsModel, is_test: bool) {
    m.displays_in_flight = true;
    m.displays.submitted = (!is_test).then(|| m.displays.edits.clone());
    if !is_test {
        let placed = m.displays.placed.clone();
        let placed = placed.unwrap_or_else(|| state::enabled_rects(&m.displays));
        m.displays.placed_before = Some(placed);
    }
    m.displays_status = if is_test {
        STATUS_TESTING.to_string()
    } else {
        STATUS_APPLYING.to_string()
    };
}

/// Submit the current edit set as a preview (`is_test`) or a real apply.
///
/// Runs on the loop thread, inside `update`: this is a wayland request build
/// plus a flush, not a blocking D-Bus round trip, and its synchronous error is
/// the only thing that can keep the in-flight latch honest (plan P4-D8).
pub fn submit(m: &mut SettingsModel, is_test: bool) {
    if m.displays_in_flight {
        return;
    }
    let Some(pump) = m.outputs.clone() else {
        // No output management at all: the page is already showing its
        // unavailable state and there is nothing to latch.
        return;
    };
    let edits = m.displays.edits.clone();
    let result = if is_test {
        pump.test_configuration(&edits)
    } else {
        pump.build_and_send_configuration(&edits)
    };
    match result {
        Ok(()) => begin_request(m, is_test),
        Err(err) => {
            m.displays_status = if is_test {
                format!("Test failed: {err}")
            } else {
                format!("Apply failed: {err}")
            };
        }
    }
}

/// Drop the pending edits: see [`reset_edits`].
pub fn revert(m: &mut SettingsModel) {
    let st = &mut m.displays;
    reset_edits(st);
    controls::repopulate(st);
    republish_view(st);
    clear_status(m);
}

/// Have the page idle, unless a Test or an Apply is under way.
fn clear_status(m: &mut SettingsModel) {
    if !m.displays_in_flight {
        m.displays_status = String::new();
    }
}

/// The page's own footer: status, Test, Revert, Apply.
///
/// The shared model footer never touches Displays — this page does not go
/// through the redb working copy at all, the compositor persists applied
/// layouts on its side.
///
/// Apply is held insensitive while a request is outstanding so a
/// `HeadsChanged`-driven repaint cannot re-enable it under one (state.rs
/// finding #15); Test is held for the same reason.
///
/// The action cluster leads and the status label takes the remaining width
/// (`hexpand`). `displays_status` changes at runtime (`on_outputs`, `submit`),
/// so a leading status label would move Test/Revert/Apply whenever its text
/// changed — the same invariant `settings/src/app.rs::footer` pins for the
/// shared footer. Leading the cluster keeps the buttons' hit targets fixed
/// whatever the status says.
#[must_use]
pub fn footer(m: &SettingsModel) -> View<Msg> {
    let dirty = state::is_edited(&m.displays);
    let busy = m.displays_in_flight;
    let live = m.outputs_available;
    let status = if m.displays_status.is_empty() {
        STATUS_READY
    } else {
        m.displays_status.as_str()
    };
    box_(
        Orientation::Horizontal,
        [
            button("Test")
                .id("displays_test")
                .sensitive(live && !busy)
                .on_click(Msg::DisplaysTest),
            button("Revert")
                .id("displays_revert")
                .sensitive(live && dirty)
                .on_click(Msg::DisplaysRevert),
            button("Apply")
                .id("displays_apply")
                .sensitive(live && dirty && !busy)
                .on_click(Msg::DisplaysApply),
            label(status)
                .id("displays_status")
                .hexpand(true)
                .halign(Align::Start),
        ],
    )
    .spacing(8u32)
    .id("displays_footer")
}

/// Fold one `zwlr_output_management_v1` message into the model.
///
/// The arm-for-arm equivalent of the glib source's `match` in the GTK page.
/// Which kind of request a reply answers rides on the reply itself as
/// `is_test`, never on `displays_in_flight` — an overlapped Test/Apply pair
/// can never have one reply read with the other's meaning.
///
/// This does not decide `Cmd`: the caller (`app::update`'s `Msg::Outputs`
/// arm) still issues `Cmd::Unwatch` for `Disconnected` — retiring the dead
/// fd's watch is a loop-level concern `on_outputs` (which only ever touches
/// the model) has no way to express, and `tests/outputs_pump.rs` gates on it.
pub fn on_outputs(m: &mut SettingsModel, msg: &OutputsMsg) {
    match msg {
        OutputsMsg::HeadsChanged(heads) => {
            m.outputs_available = true;
            let st = &mut m.displays;
            let r = state::reconcile(&st.heads, &st.edits, st.selected, heads);
            st.submitted = None;
            if r.compatible {
                controls::follow(st, heads, r.edits);
            } else {
                st.heads = heads.clone();
                st.edits = r.edits;
                st.placed = None;
            }
            st.selected = r.selected;
            // Any in-flight drag was indexed against the *old* head list, which
            // the new one may reorder or shorten (state.rs finding #2).
            st.drag = None;
            controls::repopulate(st);
            republish_view(st);
            // A `HeadsChanged` is NOT a terminal reply for an outstanding
            // Test/Apply: the compositor still owes a
            // Succeeded/Failed/Cancelled, and clearing the latch here would let
            // a second request overlap the first (state.rs finding #15).
            if r.dropped {
                m.displays_status = STATUS_DROPPED.to_string();
            } else {
                clear_status(m);
            }
        }
        OutputsMsg::ApplySucceeded { is_test } => {
            let applied = end_request(m);
            if *is_test {
                // A preview succeeded: keep the edits, and Apply, live.
                m.displays_status = STATUS_TEST_OK.to_string();
            } else {
                // The heads are told next. Until then they are known to be like this, and what
                // was changed in the meantime is yet to be applied.
                let st = &mut m.displays;
                for (head, edit) in st.heads.iter_mut().zip(applied.iter().flatten()) {
                    *head = state::applied_to(head, edit);
                }
                st.placed = None;
                m.displays_status = STATUS_APPLIED.to_string();
            }
        }
        OutputsMsg::ApplyFailed { is_test } => {
            let refused = end_request(m);
            if *is_test {
                // A preview was rejected: leave the edits intact to adjust.
                m.displays_status = STATUS_TEST_REJECTED.to_string();
            } else {
                let st = &mut m.displays;
                if let Some(refused) = refused {
                    controls::take_back(st, &refused);
                }
                controls::repopulate(st);
                republish_view(st);
                m.displays_status = STATUS_REJECTED.to_string();
            }
        }
        OutputsMsg::ApplyCancelled => {
            end_request(m);
            m.displays_status = STATUS_SUPERSEDED.to_string();
        }
        OutputsMsg::ManagerUnavailable | OutputsMsg::Disconnected => {
            end_request(m);
            m.outputs_available = false;
            m.displays_status = String::new();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outputs::OutputsMsg;
    use crate::pages::displays::fixtures;
    use crate::pages::displays::state::baseline_edit;

    fn head(name: &str, enabled: bool) -> crate::outputs::Head {
        fixtures::head(name, 1920, 1080, 0, 0, enabled)
    }

    /// A model with one enabled head and a pending, unapplied edit.
    ///
    /// Reconciliation (Task 6): `SettingsModel::for_test()` is not a name the
    /// crate exposes; `crate::app::tests::test_model()` (P1-D8's `pub(crate)`
    /// constructor, already used by Tasks 2-5's own test modules) is the
    /// equivalent it does, and it hands back the worker queues alongside the
    /// model.
    fn dirty_model() -> crate::app::SettingsModel {
        let (mut m, _workers) = crate::app::tests::test_model();
        let h = head("DP-1", true);
        m.displays.edits = vec![baseline_edit(&h)];
        m.displays.heads = vec![h];
        m.displays.selected = Some(0);
        m.displays.edits[0].position = Some((640, 480));
        m.outputs_available = true;
        m
    }

    /// Contract §2.8's named unit test.
    ///
    /// Mutation check: have the `ApplySucceeded` arm read
    /// `m.displays_in_flight` to decide whether it was a test, instead of the
    /// reply's own `is_test`; the second assertion fails. Restore.
    #[test]
    fn an_apply_reply_clears_in_flight_by_its_own_is_test_tag() {
        let mut m = dirty_model();
        begin_request(&mut m, true);
        on_outputs(&mut m, &OutputsMsg::ApplySucceeded { is_test: true });
        assert!(!m.displays_in_flight, "a terminal reply clears the latch");
        assert_eq!(m.displays_status, STATUS_TEST_OK);
        assert!(
            state::is_edited(&m.displays),
            "a preview keeps the edits live to commit"
        );

        begin_request(&mut m, false);
        on_outputs(&mut m, &OutputsMsg::ApplySucceeded { is_test: false });
        assert!(!m.displays_in_flight);
        assert_eq!(m.displays_status, STATUS_APPLIED);
        assert!(
            !state::is_edited(&m.displays),
            "a real apply leaves nothing to apply"
        );
    }

    /// Mutation check: make the `ApplyFailed { is_test: true }` arm reset the
    /// edits like the `false` arm; the retained-position assertion fails.
    /// Restore.
    #[test]
    fn a_rejected_test_keeps_the_edits_and_a_rejected_apply_resets_them() {
        let mut m = dirty_model();
        m.displays_in_flight = true;
        on_outputs(&mut m, &OutputsMsg::ApplyFailed { is_test: true });
        assert_eq!(m.displays.edits[0].position, Some((640, 480)));
        assert_eq!(m.displays_status, STATUS_TEST_REJECTED);

        begin_request(&mut m, false);
        on_outputs(&mut m, &OutputsMsg::ApplyFailed { is_test: false });
        assert_eq!(
            m.displays.edits[0].position,
            Some((0, 0)),
            "a rejected apply re-baselines from the live head"
        );
        assert!(!state::is_edited(&m.displays));
        assert_eq!(m.displays_status, STATUS_REJECTED);
    }

    /// A `HeadsChanged` is not a terminal reply: it must not re-enable the
    /// buttons under an outstanding request (state.rs finding #15).
    ///
    /// Mutation check: clear `displays_in_flight` in the `HeadsChanged` arm;
    /// this fails. Restore.
    #[test]
    fn a_heads_changed_does_not_clear_an_outstanding_request() {
        let mut m = dirty_model();
        m.displays_in_flight = true;
        on_outputs(&mut m, &OutputsMsg::HeadsChanged(vec![head("DP-1", true)]));
        assert!(
            m.displays_in_flight,
            "only a terminal reply clears the latch"
        );
        assert!(m.outputs_available);
    }

    /// A connector-set change discards pending edits and says so.
    ///
    /// Mutation check: have `reconcile` drop nothing; `dropped`
    /// comes back `false` and the status assertion fails. Restore.
    #[test]
    fn a_hotplug_that_discards_pending_edits_says_so() {
        let mut m = dirty_model();
        on_outputs(
            &mut m,
            &OutputsMsg::HeadsChanged(vec![head("DP-1", true), head("HDMI-A-1", true)]),
        );
        assert_eq!(m.displays_status, STATUS_DROPPED);
        assert_eq!(m.displays.heads.len(), 2);
        assert!(
            !state::is_edited(&m.displays),
            "a set change resets to the fresh baseline"
        );
        assert!(m.displays.drag.is_none(), "a stale drag index is dropped");
    }

    /// Mutation check: leave `outputs_available` alone in the
    /// `Disconnected` arm; this fails.
    #[test]
    fn losing_the_manager_marks_output_management_unavailable() {
        for msg in [OutputsMsg::ManagerUnavailable, OutputsMsg::Disconnected] {
            let mut m = dirty_model();
            m.displays_in_flight = true;
            on_outputs(&mut m, &msg);
            assert!(
                !m.outputs_available,
                "{msg:?} must mark the page unavailable"
            );
            assert!(!m.displays_in_flight, "and clear any outstanding request");
            assert_eq!(m.displays_status, "");
        }
    }

    /// Mutation check: drop the `ApplyCancelled` arm's `end_request`; the
    /// latch survives and this fails. Restore.
    #[test]
    fn a_cancelled_configuration_clears_the_latch_and_says_superseded() {
        let mut m = dirty_model();
        m.displays_in_flight = true;
        on_outputs(&mut m, &OutputsMsg::ApplyCancelled);
        assert!(!m.displays_in_flight);
        assert_eq!(m.displays_status, STATUS_SUPERSEDED);
    }

    /// A `HeadsChanged` republishes the view so a drag started before the
    /// next paint still maps correctly.
    ///
    /// Mutation check: drop the `republish_view` call; the view keeps its
    /// `DisplaysState::new` identity scale and this fails. Restore.
    #[test]
    fn a_heads_changed_republishes_the_canvas_view() {
        let (mut m, _workers) = crate::app::tests::test_model();
        m.outputs_available = true;
        on_outputs(&mut m, &OutputsMsg::HeadsChanged(vec![head("DP-1", true)]));
        assert!(
            m.displays.view.scale < 1.0,
            "a 1920x1080 head in a 360x240 canvas scales down, got {}",
            m.displays.view.scale
        );
    }

    /// With no pump at all (no compositor, no second connection) a submit is a
    /// status change and nothing else — never a panic, never a stuck latch.
    ///
    /// Mutation check: set `displays_in_flight = true` before the `None` check
    /// in `submit`; this fails. Restore.
    #[test]
    fn a_submit_without_a_pump_never_latches() {
        let mut m = dirty_model();
        assert!(m.outputs.is_none(), "the test model has no pump");
        submit(&mut m, true);
        assert!(!m.displays_in_flight);
        submit(&mut m, false);
        assert!(!m.displays_in_flight);
    }

    /// A second submit while one is outstanding is refused.
    ///
    /// Mutation check: drop the `displays_in_flight` guard from `submit`; the
    /// status is overwritten and this fails. Restore.
    #[test]
    fn a_submit_while_one_is_outstanding_is_refused() {
        let mut m = dirty_model();
        m.displays_in_flight = true;
        m.displays_status = STATUS_TESTING.to_string();
        submit(&mut m, false);
        assert_eq!(
            m.displays_status, STATUS_TESTING,
            "the outstanding request's status survives"
        );
    }

    /// An output that has its old size again has its neighbours where they were, unless another
    /// arrangement was made of them in the meantime. That is the one that counts then.
    // Mutation checks: forget what was placed with each size, with a click, or with each message;
    // keep it when one is dragged or switched off, or when it was applied or taken back.
    #[test]
    fn a_size_goes_back_to_the_places_that_it_had() {
        type Meanwhile = fn(&mut SettingsModel);
        fn drag(m: &mut SettingsModel, dx: f64, dy: f64) {
            let st = &mut m.displays;
            republish_view(st);
            let (view, (_, rects)) = (st.view, state::enabled_rects(st));
            let at = view.to_canvas(&rects[1]);
            let (x, y) = (at.x + at.w / 2.0, at.y + at.h / 2.0);
            canvas::drag_began(st, x, y);
            canvas::drag_ended(st, x + dx * view.scale, y + dy * view.scale);
            st.selected = Some(0);
        }
        let cases: [(&str, Meanwhile, (i32, i32)); 8] = [
            ("nothing", |_| {}, (1920, 1000)),
            (
                "another size",
                |m| {
                    m.displays.selected = Some(1);
                    controls::set_scale(&mut m.displays, 1.5);
                    controls::set_scale(&mut m.displays, 1.0);
                    m.displays.selected = Some(0);
                },
                (1920, 1000),
            ),
            ("a click", |m| drag(m, 0.0, 0.0), (1920, 1000)),
            (
                "a message",
                |m| {
                    let heads = m.displays.heads.clone();
                    on_outputs(m, &OutputsMsg::HeadsChanged(heads));
                    on_outputs(m, &OutputsMsg::ApplySucceeded { is_test: true });
                },
                (1920, 1000),
            ),
            (
                "applied",
                |m| {
                    begin_request(m, false);
                    on_outputs(m, &OutputsMsg::ApplySucceeded { is_test: false });
                },
                (1920, 0),
            ),
            ("placed", |m| drag(m, -960.0, 540.0), (0, 1080)),
            (
                "another one is off",
                |m| {
                    m.displays.selected = Some(2);
                    controls::set_enabled(&mut m.displays, false);
                    m.displays.selected = Some(0);
                },
                (1920, 0),
            ),
            (
                "changed by others",
                |m| {
                    let mut heads = m.displays.heads.clone();
                    heads[2].y = 500;
                    on_outputs(m, &OutputsMsg::HeadsChanged(heads));
                },
                (1920, 1000),
            ),
        ];
        for (name, meanwhile, expected) in cases {
            let (mut m, _workers) = crate::app::tests::test_model();
            let heads = [("DP-1", 0, 0), ("DP-2", 1920, 1000), ("DP-3", 8000, 0)];
            let heads = heads.map(|(name, x, y)| crate::outputs::Head {
                x,
                y,
                ..head(name, true)
            });
            m.displays.edits = heads.iter().map(baseline_edit).collect();
            m.displays.heads = heads.to_vec();
            m.displays.selected = Some(0);
            for scale in [1.25, 2.0] {
                controls::set_scale(&mut m.displays, scale);
            }
            let place = |m: &SettingsModel| m.displays.edits[1].position;
            assert_eq!(place(&m), Some((960, 0)), "{name}");
            meanwhile(&mut m);
            controls::set_scale(&mut m.displays, 1.0);
            assert_eq!(place(&m), Some(expected), "{name}");

            // What was placed since then is taken back with the rest.
            drag(&mut m, 200.0, 200.0);
            controls::set_scale(&mut m.displays, 2.0);
            revert(&mut m);
            controls::set_scale(&mut m.displays, 2.0);
            assert_eq!(place(&m), Some((960, 0)), "{name}, taken back");
        }
    }

    /// An output that was put next to another one is where that ends for the compositor, whatever
    /// its size, and goes along with it.
    // Mutation checks: round the size, or have it in parts of a pixel; take a scale as it is typed,
    // or as it reads.
    #[test]
    fn what_was_put_side_by_side_stays_so_with_any_scale() {
        for scale in [1.0, 1.1, 1.2, 1.25, 1.5, 1.75, 2.25, 3.0] {
            let (mut m, _workers) = crate::app::tests::test_model();
            let mut heads = vec![head("DP-1", true), head("DP-2", true)];
            heads[0].modes = vec![fixtures::mode(2560, 1440, 60_000, true)];
            heads[0].current_mode = heads[0].modes.first().copied();
            heads[1].x = 4000;
            on_outputs(&mut m, &OutputsMsg::HeadsChanged(heads));
            controls::set_scale(&mut m.displays, scale);
            // As it goes over the wire, and as wlroots divides.
            let told = (scale * 256.0).round() / 256.0;
            let edge = (2560.0 / told as f32) as i32;

            let st = &mut m.displays;
            republish_view(st);
            let at = st.view.to_canvas(&state::all_rects(st).1[1]);
            let (x, y) = (at.x + at.w / 2.0, at.y + at.h / 2.0);
            let gap = f64::from(st.edits[1].position.unwrap().0 - edge - 7);
            canvas::drag_began(st, x, y);
            canvas::drag_ended(st, x - gap * st.view.scale, y);
            st.selected = Some(0);
            assert_eq!(st.edits[1].position, Some((edge, 0)), "{scale}: put there");

            for (scale, edge) in [(1.0, 2560), (2.0, 1280), (scale, edge)] {
                controls::set_scale(st, scale);
                assert_eq!(st.edits[1].position, Some((edge, 0)), "{scale}");
            }
            // It reads the same as before once it is applied, and is no change.
            let heads = st.heads.iter().zip(&st.edits);
            st.heads = heads
                .map(|(head, edit)| state::applied_to(head, edit))
                .collect();
            for typed in [2.0, scale] {
                controls::set_scale(st, typed);
            }
            assert!(!state::is_edited(st), "{scale}");
        }
        // It was set by somebody who drops the rest, and reads 1.10 all the same.
        let (mut m, _workers) = crate::app::tests::test_model();
        let mut heads = vec![head("DP-1", true)];
        heads[0].scale = 1.09765625;
        on_outputs(&mut m, &OutputsMsg::HeadsChanged(heads));
        controls::set_scale(&mut m.displays, 1.1);
        assert!(!state::is_edited(&m.displays));
    }

    /// There is something to apply, or to take back, while anything is another than it is on:
    /// not for a click, nor for what was changed and changed back, nor once others did the same.
    // Mutation checks: go by any event of a drag, or by any change; snap with a click; go by the
    // scale to the last digit; go by outputs that are off; go on when others did the same.
    #[test]
    fn edited_is_what_differs_from_what_is_applied() {
        type Change = fn(&mut SettingsModel);
        fn drag(m: &mut SettingsModel, by: &[f64]) {
            let st = &mut m.displays;
            republish_view(st);
            let (_, rects) = state::enabled_rects(st);
            let at = st.view.to_canvas(&rects[1]);
            let (x, y) = (at.x + at.w / 2.0, at.y + at.h / 2.0);
            canvas::drag_began(st, x, y);
            for by in by {
                canvas::dragged(st, x, y + by);
            }
            let by = by.last().copied().unwrap_or_default();
            canvas::drag_ended(st, x, y + by);
        }
        let cases: [(&str, Change, bool); 11] = [
            ("nothing", |_| {}, false),
            // It is 10 pixels off the other one, which it would snap to.
            ("a click", |m| drag(m, &[]), false),
            ("an unsteady click", |m| drag(m, &[1.0, 2.0]), false),
            ("a drag", |m| drag(m, &[30.0]), true),
            ("a drag and back", |m| drag(m, &[30.0, 0.0]), false),
            (
                "a scale",
                |m| controls::set_scale(&mut m.displays, 2.0),
                true,
            ),
            (
                "a scale and back",
                |m| {
                    controls::set_scale(&mut m.displays, 2.0);
                    controls::set_scale(&mut m.displays, 1.1);
                },
                false,
            ),
            (
                "turned and back",
                |m| {
                    controls::pick_transform(&mut m.displays, 1);
                    controls::pick_transform(&mut m.displays, 0);
                },
                false,
            ),
            (
                "off",
                |m| controls::set_enabled(&mut m.displays, false),
                true,
            ),
            (
                "a place for one that is off",
                |m| {
                    m.displays.edits[2].position = Some((9, 9));
                    drag(m, &[]);
                },
                false,
            ),
            (
                "what others did as well",
                |m| {
                    controls::set_scale(&mut m.displays, 2.0);
                    let mut heads = m.displays.heads.clone();
                    heads[0].scale = 2.0;
                    let places = m.displays.edits.iter().map(|edit| edit.position);
                    for (head, place) in heads.iter_mut().zip(places) {
                        (head.x, head.y) = place.unwrap();
                    }
                    on_outputs(m, &OutputsMsg::HeadsChanged(heads));
                },
                false,
            ),
        ];
        for (name, change, is_edited) in cases {
            let (mut m, _workers) = crate::app::tests::test_model();
            let mut heads = vec![head("DP-1", true), head("DP-2", true), head("DP-3", false)];
            heads[0].scale = 1.1015625;
            heads[1].x = 1753;
            m.displays.edits = heads.iter().map(baseline_edit).collect();
            m.displays.heads = heads;
            m.displays.selected = Some(0);
            controls::repopulate(&mut m.displays);
            change(&mut m);
            assert_eq!(state::is_edited(&m.displays), is_edited, "{name}");
        }
    }

    /// Whatever comes in whichever order, the page shows what the user made of each output since,
    /// or else how it is, and there is something to apply just when that is not the same. A scale
    /// that reads like it is the same, and one that is typed stays as it was typed.
    // Mutation checks: have an output that was switched on and off again count as changed; take
    // what is changed under an Apply for applied, or for refused; keep all of an output of which
    // anything was changed; have nothing applied until the outputs are told; revert to what is
    // on, or forget the Apply, under one; keep the Apply when others came before it; compare with
    // the outputs from before; have a button on always; say that it is ready under an Apply;
    // compare scales to the last digit; have the scale read as it is applied.
    #[test]
    fn the_page_shows_what_there_is_to_apply_in_any_order_of_events() {
        use icedtea_ui::view::PropName;

        #[derive(Clone, Copy, Debug)]
        enum Do {
            Scale(f64),
            Turn,
            Switch,
            Click,
            OthersScale,
            OthersSwitch,
            Apply,
            Answer(bool),
            Revert,
        }
        /// What the user, or others, may change of an output.
        #[derive(Clone, Copy, Debug, PartialEq)]
        struct Is {
            on: bool,
            scale: f64,
            turn: i32,
        }
        #[derive(Clone, Copy, Default)]
        struct Wants {
            on: Option<bool>,
            scale: Option<f64>,
            turn: Option<i32>,
        }
        impl Wants {
            /// What makes `to` out of what `is`.
            fn of(to: Is, is: Is) -> Self {
                Self {
                    on: Some(to.on).filter(|on| *on != is.on),
                    scale: Some(to.scale).filter(|scale| *scale != is.scale),
                    turn: Some(to.turn).filter(|turn| *turn != is.turn),
                }
            }
            fn with(self, is: Is) -> Is {
                Is {
                    on: self.on.unwrap_or(is.on),
                    scale: self.scale.unwrap_or(is.scale),
                    turn: self.turn.unwrap_or(is.turn),
                }
            }
        }
        /// Nothing counts of one that is off.
        fn reads(is: Is) -> Option<(String, i32)> {
            is.on
                .then(|| (format!("{:.2}", controls::reads_as(is.scale)), is.turn))
        }
        #[derive(Clone)]
        struct World {
            displays: DisplaysState,
            in_flight: bool,
            /// How they are.
            heads: Vec<crate::outputs::Head>,
            /// What was sent, unless others came before it.
            sent: Option<Option<[Is; 2]>>,
            /// What the user made of them, if that is something else.
            wants: [Wants; 2],
        }
        impl World {
            fn live(&self) -> [Is; 2] {
                std::array::from_fn(|i| {
                    let head = &self.heads[i];
                    let (on, scale, turn) = (head.enabled, head.scale, head.transform);
                    Is { on, scale, turn }
                })
            }
            fn was(&self) -> [Is; 2] {
                self.sent.flatten().unwrap_or(self.live())
            }
            fn all(&self) -> [Is; 2] {
                std::array::from_fn(|i| self.wants[i].with(self.was()[i]))
            }
            /// The outputs are told, which were as in `before`. What was changed since stays so.
            fn tell(&mut self, m: &mut SettingsModel, before: [Is; 2], all: [Is; 2]) {
                on_outputs(m, &OutputsMsg::HeadsChanged(self.heads.clone()));
                self.wants = std::array::from_fn(|i| Wants::of(all[i], before[i]));
                self.rebase();
            }
            /// What is wanted may be how it is.
            fn rebase(&mut self) {
                let live = self.live();
                for (wants, live) in self.wants.iter_mut().zip(live) {
                    let mut to = wants.with(live);
                    if controls::reads_as(to.scale) == controls::reads_as(live.scale) {
                        to.scale = live.scale;
                    }
                    *wants = Wants::of(to, live);
                }
            }
        }
        fn step(m: &mut SettingsModel, world: &World, what: Do) -> Option<World> {
            let mut world = world.clone();
            m.displays = world.displays.clone();
            m.displays_in_flight = world.in_flight;
            m.displays_status = match world.in_flight {
                true => STATUS_APPLYING.to_string(),
                false => String::new(),
            };
            let (live, was, all) = (world.live(), world.was(), world.all());
            match what {
                Do::Scale(typed) => {
                    m.displays.selected = Some(0);
                    controls::set_scale(&mut m.displays, typed);
                    assert_eq!(controls::scale_value(&m.displays), typed, "it is typed");
                    let reads = controls::reads_as;
                    let scale = match reads(typed) == reads(live[0].scale) {
                        true => live[0].scale,
                        false => (typed * 256.0).round() / 256.0,
                    };
                    world.wants[0] = Wants::of(Is { scale, ..all[0] }, was[0]);
                }
                Do::Turn => {
                    m.displays.selected = Some(0);
                    let turn = 2 - all[0].turn;
                    controls::pick_transform(&mut m.displays, turn as usize);
                    world.wants[0] = Wants::of(Is { turn, ..all[0] }, was[0]);
                }
                Do::Switch => {
                    m.displays.selected = Some(1);
                    let on = !all[1].on;
                    controls::set_enabled(&mut m.displays, on);
                    world.wants[1] = Wants::of(Is { on, ..all[1] }, was[1]);
                }
                Do::Click => {
                    republish_view(&mut m.displays);
                    let (_, rects, _) = state::all_rects(&m.displays);
                    let at = m.displays.view.to_canvas(&rects[1]);
                    canvas::drag_began(&mut m.displays, at.x + 1.0, at.y + 1.0);
                    canvas::drag_ended(&mut m.displays, at.x + 1.0, at.y + 1.0);
                }
                Do::OthersScale | Do::OthersSwitch => {
                    if let Do::OthersScale = what {
                        world.heads[0].scale = 3.5 - world.heads[0].scale;
                    } else {
                        let head = &mut world.heads[1];
                        head.enabled = !head.enabled;
                        head.current_mode = head.modes.first().copied().filter(|_| head.enabled);
                    }
                    // It will be cancelled, and is a wish again.
                    world.sent = world.sent.map(|_| None);
                    world.tell(m, live, all);
                }
                Do::Apply if world.sent.is_none() => {
                    begin_request(m, false);
                    world.sent = Some(Some(all));
                    world.wants = Default::default();
                }
                Do::Answer(is_ok) => match world.sent.take()? {
                    None if is_ok => on_outputs(m, &OutputsMsg::ApplyCancelled),
                    Some(sent) if is_ok => {
                        for (head, sent) in world.heads.iter_mut().zip(sent) {
                            head.enabled = sent.on;
                            (head.scale, head.transform) = (sent.scale, sent.turn);
                            head.current_mode = head.modes.first().copied().filter(|_| sent.on);
                        }
                        on_outputs(m, &OutputsMsg::ApplySucceeded { is_test: false });
                        check(m, &world, "applied");
                        world.tell(m, sent, all);
                    }
                    Some(_) => {
                        on_outputs(m, &OutputsMsg::ApplyFailed { is_test: false });
                        world.rebase();
                    }
                    None => return None,
                },
                Do::Revert => {
                    revert(m);
                    world.wants = Default::default();
                }
                Do::Apply => return None,
            }
            world.displays = m.displays.clone();
            world.in_flight = m.displays_in_flight;
            Some(world)
        }
        fn check(m: &SettingsModel, world: &World, how: &str) {
            let (was, all) = (world.was(), world.all());
            for (edit, expected) in m.displays.edits.iter().zip(all) {
                let is = (edit.enabled, edit.scale, edit.transform);
                let expected = (expected.on, Some(expected.scale), Some(expected.turn));
                assert_eq!(is, expected, "{how}: {}", edit.name);
                assert!(!edit.enabled || edit.mode.is_some(), "{how}: no mode");
            }
            if m.displays.selected == Some(0) {
                // As it was typed, or as it reads.
                let off = controls::scale_value(&m.displays) - all[0].scale;
                assert!(off.abs() < 0.008, "{how}: the field is {off} off");
            }
            let is_edited = all.map(reads) != was.map(reads);
            assert_eq!(state::is_edited(&m.displays), is_edited, "{how}");
            let is_on = |button: &View<Msg>| button.props.bool(PropName::Sensitive, true);
            let on: Vec<bool> = footer(m).children[..3].iter().map(is_on).collect();
            let is_free = !m.displays_in_flight;
            assert_eq!(on, [is_free, is_edited, is_edited && is_free], "{how}");
            assert_eq!(m.displays_in_flight, world.sent.is_some(), "{how}");
            assert!(is_free || m.displays_status == STATUS_APPLYING, "{how}");
        }
        fn go(m: &mut SettingsModel, world: &World, all: &[Do], done: &mut Vec<Do>, left: usize) {
            for what in all.iter().filter(|_| left > 0) {
                done.push(*what);
                if let Some(next) = step(m, world, *what) {
                    check(m, &next, &format!("{done:?}"));
                    go(m, &next, all, done, left - 1);
                }
                done.pop();
            }
        }
        for scale in [1.1015625, 0.625, 0.875, 1.15625] {
            let all = [
                Do::Scale(controls::reads_as(scale)),
                Do::Scale(2.0),
                // It reads 1.15 as it is typed, and 1.14 as it is applied.
                Do::Scale(1.145),
                Do::Turn,
                Do::Switch,
                Do::Click,
                Do::OthersScale,
                Do::OthersSwitch,
                Do::Apply,
                Do::Answer(true),
                Do::Answer(false),
                Do::Revert,
            ];
            let (mut m, _workers) = crate::app::tests::test_model();
            let mut heads = vec![head("DP-1", true), head("DP-3", false)];
            heads[0].scale = scale;
            // Next to none, so that it keeps its place.
            heads[1].x = 9000;
            heads[1].current_mode = None;
            on_outputs(&mut m, &OutputsMsg::HeadsChanged(heads.clone()));
            let world = World {
                displays: m.displays.clone(),
                in_flight: false,
                heads,
                sent: None,
                wants: Default::default(),
            };
            go(&mut m, &world, &all, &mut vec![Do::Scale(scale)], 5);
        }
    }

    /// What others change of an output is on the page, unless the user has changed just that, and
    /// not only had it pushed along. Whatever is changed before and after an Apply that is refused, no output comes to lie over
    /// another one that the user has not put there, and without a change since then they are all
    /// where they are on.
    // Mutation checks: keep all of an output that was pushed along; take back outputs as a whole; do not arrange them again, or go by what is
    // on also if they were placed since; have one that is on again where it was.
    #[test]
    fn a_refused_apply_leaves_no_output_over_another() {
        use crate::pages::displays_canvas::Rect;

        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Do {
            Scale(f64),
            Turn,
            Switch(usize),
            /// Put the last one on the left of the first, or next to that.
            Place(bool),
            Apply,
            Refuse,
            /// Somebody else switches the last one, or sets the scale of the first, or places the
            /// second.
            Others(usize),
            Revert,
        }
        const ALL: [Do; 13] = [
            Do::Scale(0.5),
            Do::Scale(2.0),
            Do::Turn,
            Do::Switch(1),
            Do::Switch(2),
            Do::Place(true),
            Do::Place(false),
            Do::Apply,
            Do::Refuse,
            Do::Others(0),
            Do::Others(1),
            Do::Others(2),
            Do::Revert,
        ];
        /// Which ones lie over each other.
        fn over((heads, rects): &(Vec<usize>, Vec<Rect>)) -> Vec<(usize, usize)> {
            let all = heads.iter().zip(rects);
            let pairs = all
                .clone()
                .flat_map(|one| all.clone().map(move |o| (one, o)));
            pairs
                .filter(|((a, one), (b, other))| a < b && one.is_over(other))
                .map(|((a, _), (b, _))| (*a, *b))
                .collect()
        }
        fn go(m: &mut SettingsModel, done: &mut Vec<Do>, left: usize) {
            let before = m.displays.clone();
            let in_flight = m.displays_in_flight;
            let live: Vec<HeadEdit> = before.heads.iter().map(baseline_edit).collect();
            for what in ALL.into_iter().filter(|_| left > 0) {
                m.displays = before.clone();
                m.displays_in_flight = in_flight;
                let st = &mut m.displays;
                match what {
                    Do::Scale(scale) => {
                        st.selected = Some(0);
                        controls::set_scale(st, scale);
                    }
                    Do::Turn => {
                        st.selected = Some(1);
                        controls::pick_transform(st, (1 - st.edits[1].transform.unwrap()) as usize);
                    }
                    Do::Switch(head) => {
                        st.selected = Some(head);
                        let on = !st.edits[head].enabled;
                        controls::set_enabled(st, on);
                    }
                    Do::Place(is_left) => {
                        let (_, rects, _) = state::all_rects(st);
                        let x = if is_left { -rects[2].w } else { rects[0].w };
                        st.edits[2].position = Some((rects[0].x as i32 + x as i32, 0));
                        // One that is off is in no arrangement.
                        st.placed = st.placed.take().filter(|_| !st.edits[2].enabled);
                    }
                    Do::Apply if !in_flight => begin_request(m, false),
                    Do::Refuse if in_flight => {
                        on_outputs(m, &OutputsMsg::ApplyFailed { is_test: false });
                    }
                    Do::Apply | Do::Refuse => continue,
                    Do::Revert => revert(m),
                    Do::Others(i) => {
                        let mut heads = before.heads.clone();
                        match i {
                            0 => heads[0].scale = 3.5 - heads[0].scale,
                            1 => heads[1].y = 100 - heads[1].y,
                            _ => heads[2].enabled = !heads[2].enabled,
                        }
                        heads.rotate_left(1);
                        on_outputs(m, &OutputsMsg::HeadsChanged(heads.clone()));
                        let mut turned = std::mem::replace(&mut m.displays, before.clone()).edits;
                        heads.rotate_right(1);
                        turned.rotate_right(1);
                        on_outputs(m, &OutputsMsg::HeadsChanged(heads));
                        assert_eq!(turned, m.displays.edits, "{done:?}: in another order");
                        let is_as_on = before.edits == live;
                        assert!(
                            !is_as_on || !state::is_edited(&m.displays),
                            "{done:?}, {what:?}"
                        );
                        let st = &m.displays;
                        for (i, was) in before.edits.iter().enumerate() {
                            let (now, is) = (&st.edits[i], baseline_edit(&st.heads[i]));
                            let follows = |is_same: bool, follows: bool| {
                                assert!(!is_same || follows, "{done:?}, {what:?}: output {i}");
                            };
                            follows(was.enabled == live[i].enabled, now.enabled == is.enabled);
                            follows(was.scale == live[i].scale, now.scale == is.scale);
                            follows(
                                was.transform == live[i].transform,
                                now.transform == is.transform,
                            );
                        }
                    }
                }
                done.push(what);
                let st = &m.displays;
                let is_users = matches!(what, Do::Switch(_) | Do::Place(_) | Do::Others(_));
                // They go back to where the user last had them.
                let mut allowed = before.placed.as_ref().map(over).unwrap_or_default();
                allowed.extend(over(&state::enabled_rects(&before)));
                let applied = state::applied_edits(&before);
                for edits in [&live, &applied] {
                    allowed.extend(over(&state::rects_of(edits, &st.heads)));
                }
                let new = over(&state::enabled_rects(st));
                let is_known = new.iter().all(|pair| allowed.contains(pair));
                assert!(is_users || is_known, "{done:?}: {new:?}");
                let undone = [&[Do::Apply, Do::Refuse][..], &[Do::Revert, Do::Refuse]];
                if undone.iter().any(|undone| done.ends_with(undone)) {
                    assert!(!state::is_edited(st), "{done:?}");
                }
                go(m, done, left - 1);
                done.pop();
            }
        }
        let (mut m, _workers) = crate::app::tests::test_model();
        let mut heads = ["DP-1", "DP-2", "DP-3"].map(|name| head(name, true));
        (heads[1].x, heads[2].x) = (1920, 3840);
        on_outputs(&mut m, &OutputsMsg::HeadsChanged(heads.to_vec()));
        go(&mut m, &mut Vec::new(), 5);

        // What the user placed since then stays there, and the rest goes along with the sizes.
        let st = &mut m.displays;
        st.edits = heads.iter().map(baseline_edit).collect();
        st.placed = None;
        st.selected = Some(0);
        controls::set_scale(st, 2.0);
        m.displays_in_flight = false;
        begin_request(&mut m, false);
        m.displays.edits[2].position = Some((-1920, 0));
        m.displays.placed = None;
        on_outputs(&mut m, &OutputsMsg::ApplyFailed { is_test: false });
        let places = m.displays.edits.iter().map(|edit| edit.position.unwrap().0);
        assert_eq!(places.collect::<Vec<_>>(), [0, 1920, -1920]);
    }

    /// Revert re-baselines the edits, clears dirty, and empties the status —
    /// the GTK `revert_btn` handler exactly.
    ///
    /// Reconciliation (brief step 1): the brief's version of this test uses
    /// `dirty_model()`'s single head and drags *its* position, expecting the
    /// scale to shrink. `displays_canvas::content_bounds` unions rect
    /// extents (`state.rs`/`displays_canvas.rs`), so a *single* rect's
    /// bounding box is exactly its own width/height regardless of where it
    /// sits — translating one head alone can never change the computed
    /// scale, so that assertion can never pass no matter how `revert` is
    /// implemented. This version drags one head of a *two*-head layout far
    /// from the other, which does grow the union bbox (and shrink the
    /// scale) the way the brief's docstring describes, then reverts it.
    ///
    /// Mutation check: drop the `republish_view` call from `revert`; the view
    /// keeps the dragged layout's scale and this fails. Restore.
    #[test]
    fn revert_rebaselines_the_edits_and_republishes_the_view() {
        let (mut m, _workers) = crate::app::tests::test_model();
        let h1 = head("DP-1", true);
        let mut h2 = head("HDMI-A-1", true);
        h2.x = 1920;
        m.displays.edits = vec![baseline_edit(&h1), baseline_edit(&h2)];
        m.displays.heads = vec![h1, h2];
        m.displays.selected = Some(1);
        m.outputs_available = true;

        m.displays.edits[1].position = Some((4000, 4000));
        republish_view(&mut m.displays);
        let dragged_scale = m.displays.view.scale;

        revert(&mut m);
        assert_eq!(m.displays.edits[1].position, Some((1920, 0)));
        assert!(!state::is_edited(&m.displays));
        assert_eq!(m.displays_status, "");
        assert!(
            m.displays.view.scale > dragged_scale,
            "a smaller layout fits at a larger scale: {} vs {dragged_scale}",
            m.displays.view.scale
        );
    }

    /// Collect every `id` set anywhere in a `View` tree. `icedtea_ui` exposes
    /// no `ids_of` (reconciliation, matching `pages::displays::controls`'s
    /// own `view_ids`: contract §4.4's id is `PropName::Id` on `Props`, and
    /// `View`'s `children` is a plain public field) — this walks the raw,
    /// unbuilt tree `footer` returns directly.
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

    /// Mutation check: drop `.sensitive(...)` from the Apply button; the
    /// footer's id set is unchanged but the interaction gate in Task 11 fails.
    /// Assert the ids here so a rename is caught early.
    #[test]
    fn the_footer_ids_are_the_contract_ids() {
        let m = dirty_model();
        let ids = view_ids(&footer(&m));
        for id in [
            "displays_status",
            "displays_test",
            "displays_revert",
            "displays_apply",
        ] {
            assert!(
                ids.iter().any(|got| got == id),
                "missing id {id}; got {ids:?}"
            );
        }
    }

    /// Mutation check: return the content branch unconditionally from `view`;
    /// the unavailable id disappears and this fails. Restore.
    #[test]
    fn an_unavailable_page_shows_only_its_explanation() {
        let (mut m, _workers) = crate::app::tests::test_model();
        m.outputs_available = false;
        let ids = view_ids(&view(&m));
        assert!(ids.iter().any(|id| id == "displays_unavailable"));
        assert!(
            !ids.iter().any(|id| id == "displays_canvas"),
            "no canvas while output management is unavailable; got {ids:?}"
        );
    }

    /// Mutation check: drop `controls::view(m)` from the content branch; the
    /// `displays_enabled` id disappears and this fails. Restore.
    #[test]
    fn an_available_page_shows_canvas_controls_and_footer() {
        let mut m = dirty_model();
        m.outputs_available = true;
        let ids = view_ids(&view(&m));
        for id in [
            "displays_canvas",
            "displays_enabled",
            "displays_resolution",
            "displays_refresh",
            "displays_scale",
            "displays_transform",
            "displays_position",
            "displays_status",
            "displays_test",
            "displays_revert",
            "displays_apply",
        ] {
            assert!(
                ids.iter().any(|got| got == id),
                "missing id {id}; got {ids:?}"
            );
        }
    }
}
